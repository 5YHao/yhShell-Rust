#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]
mod agent;
mod app_password;
mod backend;
mod history;
mod ssh;
mod store;
mod transfer;
mod updater;
mod zmodem;
use serde_json::{Value, json};
use std::sync::Arc;
use tauri::{Manager, WebviewUrl, WebviewWindow, WebviewWindowBuilder};
use tauri_runtime::ResizeDirection;

#[cfg(windows)]
fn set_window_border_theme(window: &WebviewWindow, theme: &str) -> tauri::Result<bool> {
    use std::ffi::c_void;

    const DWMWA_BORDER_COLOR: u32 = 34;
    #[link(name = "dwmapi.dll", kind = "raw-dylib", modifiers = "+verbatim")]
    unsafe extern "system" {
        fn DwmSetWindowAttribute(
            hwnd: *mut c_void,
            attribute: u32,
            value: *const c_void,
            size: u32,
        ) -> i32;
    }

    let hwnd = window.hwnd()?;
    let color: u32 = if theme.trim().eq_ignore_ascii_case("dark") {
        0x003A2A21
    } else {
        0x00E9DFD8
    };
    // DWM expects a COLORREF; the stack value stays valid for the synchronous call.
    let status = unsafe {
        DwmSetWindowAttribute(
            hwnd.0,
            DWMWA_BORDER_COLOR,
            (&raw const color).cast(),
            size_of::<u32>() as u32,
        )
    };
    Ok(status >= 0)
}

#[tauri::command]
async fn backend_call(
    window: WebviewWindow,
    app: tauri::AppHandle,
    method: String,
    args: Vec<Value>,
) -> Value {
    let backend = app.state::<Arc<backend::Backend>>();
    if window.label() != "main" {
        return json!({"ok":false,"error":"不受信任的窗口"});
    }
    let native: Option<tauri::Result<Value>> = match method.as_str() {
        "window_state" => Some(
            window
                .is_maximized()
                .map(|v| json!({"ok":true,"maximized":v})),
        ),
        "window_minimize" => Some(window.minimize().map(|_| json!({"ok":true}))),
        "window_toggle_maximize" => Some((|| {
            if window.is_maximized()? {
                window.unmaximize()?;
            } else {
                window.maximize()?;
            }
            Ok(json!({"ok":true,"maximized":window.is_maximized()?}))
        })()),
        "window_drag" => Some(window.start_dragging().map(|_| json!({"ok":true}))),
        "window_resize" => {
            let direction = match args.first().and_then(Value::as_str).unwrap_or("") {
                "n" | "top" => Some(ResizeDirection::North),
                "s" | "bottom" => Some(ResizeDirection::South),
                "e" | "right" => Some(ResizeDirection::East),
                "w" | "left" => Some(ResizeDirection::West),
                "ne" | "top-right" => Some(ResizeDirection::NorthEast),
                "nw" | "top-left" => Some(ResizeDirection::NorthWest),
                "se" | "bottom-right" => Some(ResizeDirection::SouthEast),
                "sw" | "bottom-left" => Some(ResizeDirection::SouthWest),
                _ => None,
            };
            Some(
                direction
                    .map_or(Ok(()), |d| {
                        window.as_ref().window().start_resize_dragging(d)
                    })
                    .map(|_| json!({"ok":true})),
            )
        }
        #[cfg(windows)]
        "window_set_theme" => {
            let theme = args.first().and_then(Value::as_str).unwrap_or("");
            Some(set_window_border_theme(&window, theme).map(|applied| json!({"ok":true,"applied":applied})))
        }
        #[cfg(not(windows))]
        "window_set_theme" => Some(Ok(json!({"ok":true,"applied":false}))),
        "set_title" => Some(
            window
                .set_title(
                    args.first()
                        .and_then(Value::as_str)
                        .unwrap_or("yhShell-Rust"),
                )
                .map(|_| json!({"ok":true})),
        ),
        "window_close" | "shutdown" => Some(window.close().map(|_| json!({"ok":true}))),
        "__smoke_result" if std::env::args().any(|a| a == "--smoke-test") => {
            if let Some(result) = args.first() {
                let directory = backend.store.lock().unwrap().directory.clone();
                let _ = std::fs::write(directory.join("smoke-result.json"), result.to_string());
            }
            Some(window.close().map(|_| json!({"ok":true})))
        }
        _ => None,
    };
    if let Some(result) = native {
        return result
            .unwrap_or_else(|e| json!({"ok":false,"error":e.to_string(),"message":e.to_string()}));
    }
    let backend = backend.inner().clone();
    tauri::async_runtime::spawn_blocking(move || {
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let result = backend.call(&method, &args);
            if method == "bootstrap" && result["ok"] == true {
                backend.start_background();
            }
            result
        }))
        .unwrap_or_else(|_| json!({"ok":false,"error":"后端操作异常"}))
    })
    .await
    .unwrap_or_else(|e| json!({"ok":false,"error":e.to_string()}))
}

fn main() {
    if let Err(error) = run() {
        eprintln!("{error}");
        let dir = std::env::var("LOCALAPPDATA").unwrap_or(".".into());
        let path = std::path::PathBuf::from(dir).join("yhShell-Rust/logs");
        let _ = std::fs::create_dir_all(&path);
        let _ = std::fs::write(path.join("startup.log"), error);
        std::process::exit(1);
    }
}
fn run() -> Result<(), String> {
    let backend = backend::Backend::new()?;
    if std::env::args().any(|a| a == "--self-check") {
        let auth = backend.call("auth_status", &[]);
        if auth["ok"] != true {
            return Err(auth.to_string());
        }
        println!(
            "{}",
            json!({"ok":true,"version":env!("CARGO_PKG_VERSION"),"authStatus":auth["status"],"config":backend.store.lock().unwrap().directory})
        );
        return Ok(());
    }
    if std::env::args().any(|a| a == "--stdio-api") {
        use std::io::{BufRead, Write};
        for line in std::io::stdin().lock().lines() {
            let line = line.map_err(|e| e.to_string())?;
            let r = match serde_json::from_str::<Value>(&line) {
                Ok(v) => backend.call(
                    v["method"].as_str().unwrap_or(""),
                    v["args"].as_array().map(Vec::as_slice).unwrap_or(&[]),
                ),
                Err(e) => json!({"ok":false,"error":e.to_string()}),
            };
            println!("{r}");
            let _ = std::io::stdout().flush();
        }
        return Ok(());
    }
    let data_directory = backend.store.lock().unwrap().directory.join("webview");
    let smoke = std::env::args().any(|a| a == "--smoke-test");
    let app = tauri::Builder::default()
        .manage(backend.clone())
        .invoke_handler(tauri::generate_handler![backend_call])
        .setup(move |app| {
            let mut builder = WebviewWindowBuilder::new(app, "main", WebviewUrl::default())
                .title("yhShell-Rust")
                .inner_size(1280., 720.)
                .position(8., 8.)
                .min_inner_size(960., 600.)
                .decorations(false)
                .data_directory(data_directory)
                .on_navigation(|url| {
                    let trusted = matches!(url.scheme(), "http" | "https")
                        && url.host_str() == Some("tauri.localhost") && url.port().is_none();
                    let app_protocol = url.scheme() == "tauri" && url.host_str() == Some("localhost");
                    let dev = cfg!(dev) && url.scheme() == "http"
                        && url.host_str() == Some("localhost") && url.port() == Some(1420);
                    url.username().is_empty() && url.password().is_none() && (trusted || app_protocol || dev)
                });
            if smoke {
                builder = builder.initialization_script("window.addEventListener('DOMContentLoaded', () => setTimeout(() => { window.pywebview.api.__smoke_result({ booted: document.querySelector('#app')?.hidden === false || document.querySelector('#startup-form')?.hidden === false, errors: window.__yhErrors || [], title: document.title }); }, 5000));");
            }
            builder.build()?;
            Ok(())
        })
        .on_window_event(|window, event| {
            if matches!(event, tauri::WindowEvent::CloseRequested { .. }) {
                window.state::<Arc<backend::Backend>>().sessions.dispatch("shutdown_sessions", &[]);
            }
        })
        .build(tauri::generate_context!())
        .map_err(|e| e.to_string())?;
    app.run(move |_, event| {
        if matches!(event, tauri::RunEvent::Exit) {
            backend.sessions.dispatch("shutdown_sessions", &[]);
        }
    });
    Ok(())
}
