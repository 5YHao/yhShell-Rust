#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]
mod agent;
mod backend;
mod history;
mod ssh;
mod store;
mod transfer;
mod updater;
mod zmodem;
use include_dir::{Dir, include_dir};
use serde_json::{Value, json};
use tao::{
    event::{Event, WindowEvent},
    event_loop::{ControlFlow, EventLoopBuilder},
    window::{ResizeDirection, WindowBuilder},
};
use wry::{
    WebViewBuilder,
    http::{Response, StatusCode},
};
static WEB: Dir<'_> = include_dir!("$CARGO_MANIFEST_DIR/web");
#[derive(Debug)]
enum AppEvent {
    Call(Value),
    Reply(u64, Value),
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
        let v = backend.call("bootstrap", &[]);
        if v["ok"] != true {
            return Err(v.to_string());
        }
        println!(
            "{}",
            json!({"ok":true,"version":env!("CARGO_PKG_VERSION"),"snippetGroups":v["snippets"].as_array().map(Vec::len),"config":backend.store.lock().unwrap().directory})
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
    let event_loop = EventLoopBuilder::<AppEvent>::with_user_event().build();
    let proxy = event_loop.create_proxy();
    let window = WindowBuilder::new()
        .with_title("yhShell Rust")
        .with_inner_size(tao::dpi::LogicalSize::new(1440., 900.))
        .with_min_inner_size(tao::dpi::LogicalSize::new(960., 600.))
        .with_decorations(false)
        .build(&event_loop)
        .map_err(|e| e.to_string())?;
    let ipc = proxy.clone();
    let data_directory = backend.store.lock().unwrap().directory.join("webview");
    let mut web_context = wry::WebContext::new(Some(data_directory));
    let webview = WebViewBuilder::new_with_web_context(&mut web_context)
        .with_custom_protocol("yhshell".into(), move |_, request| {
            let path = request.uri().path().trim_start_matches('/');
            let path = if path.is_empty() { "index.html" } else { path };
            let mime = match path.rsplit('.').next().unwrap_or("") {
                "html" => "text/html; charset=utf-8",
                "js" => "application/javascript; charset=utf-8",
                "css" => "text/css; charset=utf-8",
                "png" => "image/png",
                "ico" => "image/x-icon",
                _ => "application/octet-stream",
            };
            match WEB.get_file(path) {
                Some(file) => Response::builder().header("Content-Type", mime)
                    .header("Content-Security-Policy", "default-src 'self' data: blob:; script-src 'self' 'unsafe-inline'; style-src 'self' 'unsafe-inline'; img-src 'self' data: https:; connect-src 'self'; object-src 'none'; frame-src 'none'")
                    .body(std::borrow::Cow::Borrowed(file.contents())).unwrap(),
                None => Response::builder().status(StatusCode::NOT_FOUND)
                    .body(std::borrow::Cow::Borrowed(&[][..])).unwrap(),
            }
        })
        .with_ipc_handler(move |request| {
            if let Ok(value) = serde_json::from_str::<Value>(request.body()) {
                let _ = ipc.send_event(AppEvent::Call(value));
            }
        })
        .with_navigation_handler(|value| {
            url::Url::parse(&value).is_ok_and(|u| {
                u.username().is_empty() && u.password().is_none() && u.port().is_none()
                    && ((matches!(u.scheme(), "http" | "https") && u.host_str() == Some("yhshell.localhost"))
                        || (u.scheme() == "yhshell" && u.host_str() == Some("localhost")))
            })
        })
        .with_url("yhshell://localhost/index.html")
        .build(&window).map_err(|e| e.to_string())?;
    backend.start_background();
    let smoke = std::env::args().any(|a| a == "--smoke-test");
    if smoke {
        webview.evaluate_script("setTimeout(() => { const errors = window.__yhErrors || []; window.pywebview.api.__smoke_result({ booted: !!document.querySelector('#app'), errors, title: document.title }); }, 5000);").map_err(|e| e.to_string())?;
    }
    event_loop.run(move |event, _, control_flow| {
        *control_flow = ControlFlow::Wait;
        match event {
            Event::WindowEvent {
                event: WindowEvent::CloseRequested,
                ..
            } => {
                backend.sessions.dispatch("shutdown_sessions", &[]);
                *control_flow = ControlFlow::Exit;
            }
            Event::UserEvent(AppEvent::Reply(id, v)) => {
                let script = format!("window.__rustResolve({id},{});", v);
                let _ = webview.evaluate_script(&script);
            }
            Event::UserEvent(AppEvent::Call(v)) => {
                let id = v["id"].as_u64().unwrap_or(0);
                let m = v["method"].as_str().unwrap_or("");
                let args = v["args"].as_array().cloned().unwrap_or_default();
                let native: Option<Value> = match m {
                    "__smoke_result" if smoke => {
                        if let Some(result) = args.first() {
                            let directory = backend.store.lock().unwrap().directory.clone();
                            let _ = std::fs::write(
                                directory.join("smoke-result.json"),
                                result.to_string(),
                            );
                        }
                        *control_flow = ControlFlow::Exit;
                        Some(json!({"ok":true}))
                    }
                    "window_state" => Some(json!({"ok":true,"maximized":window.is_maximized()})),
                    "window_minimize" => {
                        window.set_minimized(true);
                        Some(json!({"ok":true}))
                    }
                    "window_toggle_maximize" => {
                        window.set_maximized(!window.is_maximized());
                        Some(json!({"ok":true,"maximized":window.is_maximized()}))
                    }
                    "window_drag" => {
                        let _ = window.drag_window();
                        Some(json!({"ok":true}))
                    }
                    "window_resize" => {
                        let edge = args.first().and_then(Value::as_str).unwrap_or("");
                        let d = match edge {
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
                        if let Some(d) = d {
                            let _ = window.drag_resize_window(d);
                        }
                        Some(json!({"ok":true}))
                    }
                    "window_set_theme" => Some(json!({"ok":true})),
                    "set_title" => {
                        window.set_title(
                            args.first()
                                .and_then(Value::as_str)
                                .unwrap_or("yhShell Rust"),
                        );
                        Some(json!({"ok":true}))
                    }
                    "window_close" | "shutdown" => {
                        backend.sessions.dispatch("shutdown_sessions", &[]);
                        *control_flow = ControlFlow::Exit;
                        Some(json!({"ok":true}))
                    }
                    _ => None,
                };
                if let Some(value) = native {
                    let _ =
                        webview.evaluate_script(&format!("window.__rustResolve({id},{value});"));
                } else {
                    let b = backend.clone();
                    let p = proxy.clone();
                    let method = m.to_owned();
                    std::thread::spawn(move || {
                        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                            b.call(&method, &args)
                        }))
                        .unwrap_or_else(|_| json!({"ok":false,"error":"后端操作异常"}));
                        let _ = p.send_event(AppEvent::Reply(id, result));
                    });
                }
            }
            _ => {}
        }
    });
}
