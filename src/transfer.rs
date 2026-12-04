//! UI-facing transfer job. Native dialogs are intentionally owned by the application.
use crate::zmodem::{self, Codec, Link, Progress};
use serde_json::{Value, json};
use std::{
    path::PathBuf,
    sync::{
        Arc, Condvar, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    thread,
    time::{Duration, SystemTime, UNIX_EPOCH},
};
static NEXT: AtomicU64 = AtomicU64::new(1);
pub fn now() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs_f64()
}
pub fn default_download_dir() -> PathBuf {
    let home = std::env::var_os("USERPROFILE")
        .or_else(|| std::env::var_os("HOME"))
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."));
    let d = home.join("Downloads");
    if d.is_dir() {
        d.join("yhShell")
    } else {
        home.join("yhShell")
    }
}
pub fn human_size(size: u64) -> String {
    let mut n = size as f64;
    for unit in ["B", "KB", "MB", "GB", "TB"] {
        if n < 1024. || unit == "TB" {
            return if unit == "B" {
                format!("{n:.0} {unit}")
            } else {
                format!("{n:.1} {unit}")
            };
        }
        n /= 1024.;
    }
    String::new()
}
struct State {
    snapshot: Value,
    options: Option<Value>,
    cancelled: bool,
    finished: bool,
    base: u64,
    start: f64,
}
#[derive(Clone)]
pub struct ZmodemTransfer {
    pub link: Link,
    inner: Arc<(Mutex<State>, Condvar)>,
}
impl ZmodemTransfer {
    pub fn start(link: Link, settings: Value) -> Self {
        let id = NEXT.fetch_add(1, Ordering::Relaxed);
        let state = State {
            snapshot: json!({"id":id,"direction":"","phase":"starting","file":"","files":[],"fileSize":0,"fileDone":0,"doneBytes":0,"totalBytes":0,"percent":0,"speed":0,"directory":"","savedTo":"","message":"","error":"","startedAt":now(),"finishedAt":0,"confirm":false,"filesDone":0}),
            options: None,
            cancelled: false,
            finished: false,
            base: 0,
            start: 0.,
        };
        let this = Self {
            link,
            inner: Arc::new((Mutex::new(state), Condvar::new())),
        };
        let t = this.clone();
        thread::spawn(move || {
            let result = t.run(settings);
            let mut s = t.inner.0.lock().unwrap();
            let phase = if s.cancelled {
                "cancelled"
            } else if result.is_err() {
                "error"
            } else {
                "done"
            };
            s.snapshot["phase"] = json!(phase);
            s.snapshot["finishedAt"] = json!(now());
            s.snapshot["confirm"] = json!(false);
            if let Err(e) = result {
                s.snapshot["error"] = json!(e);
            } else {
                s.snapshot["message"] = json!("传输完成");
                s.snapshot["percent"] = json!(100);
            }
            s.finished = true;
        });
        this
    }
    fn run(&self, settings: Value) -> Result<(), String> {
        let mut codec = Codec::new(self.link.clone());
        let h = codec.header(15)?;
        let direction = match h.frame {
            0 => "download",
            1 => "upload",
            _ => return Err("意外的 ZMODEM 握手帧".into()),
        };
        let directory = settings["downloadDir"]
            .as_str()
            .filter(|s| !s.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(default_download_dir);
        let prompt = direction == "upload" || settings["confirm"].as_bool().unwrap_or(false);
        let options = {
            let (m, c) = &*self.inner;
            let mut s = m.lock().unwrap();
            s.snapshot["direction"] = json!(direction);
            s.snapshot["directory"] = json!(directory);
            s.snapshot["phase"] = json!(if prompt { "prompt" } else { "starting" });
            s.snapshot["confirm"] = json!(prompt);
            if prompt {
                let deadline = std::time::Instant::now() + Duration::from_secs(120);
                while s.options.is_none() && !s.cancelled {
                    let d = deadline.saturating_duration_since(std::time::Instant::now());
                    if d.is_zero() {
                        drop(s);
                        self.link.cancel();
                        return Err("等待确认超时，已取消".into());
                    }
                    s = c.wait_timeout(s, d).unwrap().0;
                }
            }
            if s.cancelled {
                return Err("已取消传输".into());
            }
            let opts = s.options.clone().unwrap_or(json!({}));
            s.start = now();
            s.snapshot["phase"] = json!("transferring");
            s.snapshot["confirm"] = json!(false);
            opts
        };
        let t = self.clone();
        let callback = move |p| t.progress(p);
        if direction == "download" {
            let dir = options["directory"]
                .as_str()
                .map(PathBuf::from)
                .unwrap_or(directory);
            zmodem::receive(
                &mut codec,
                &dir,
                settings["overwrite"].as_bool().unwrap_or(false),
                callback,
            )
        } else {
            let paths = options["files"]
                .as_array()
                .or_else(|| options["paths"].as_array())
                .map(|a| {
                    a.iter()
                        .filter_map(Value::as_str)
                        .map(PathBuf::from)
                        .filter(|p| p.is_file())
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default();
            if paths.is_empty() {
                self.link.cancel();
                return Err("没有选择要发送的文件".into());
            }
            self.inner.0.lock().unwrap().snapshot["totalBytes"] = json!(
                paths
                    .iter()
                    .filter_map(|p| p.metadata().ok())
                    .map(|m| m.len())
                    .sum::<u64>()
            );
            zmodem::send(&mut codec, h, &paths, callback)
        }
    }
    fn progress(&self, p: Progress) {
        let mut s = self.inner.0.lock().unwrap();
        match p {
            Progress::File(name, size) => {
                s.base = s.snapshot["doneBytes"].as_u64().unwrap_or(0);
                s.snapshot["file"] = json!(name);
                s.snapshot["files"]
                    .as_array_mut()
                    .unwrap()
                    .push(json!(name));
                s.snapshot["fileSize"] = json!(size);
                s.snapshot["fileDone"] = json!(0);
            }
            Progress::Bytes(done, total) => {
                s.snapshot["fileDone"] = json!(done);
                s.snapshot["fileSize"] = json!(total);
                s.snapshot["doneBytes"] = json!(s.base + done);
                s.snapshot["percent"] = json!(if total > 0 {
                    100. * done as f64 / total as f64
                } else {
                    0.
                });
                s.snapshot["speed"] =
                    json!(((s.base + done) as f64 / (now() - s.start).max(0.001)) as u64);
            }
            Progress::Done(_, size, path) => {
                s.snapshot["savedTo"] = json!(path);
                s.snapshot["fileDone"] = json!(size);
                s.snapshot["doneBytes"] = json!(s.base + size);
                s.snapshot["filesDone"] = json!(s.snapshot["filesDone"].as_u64().unwrap_or(0) + 1);
            }
        }
    }
    pub fn snapshot(&self) -> Value {
        self.inner.0.lock().unwrap().snapshot.clone()
    }
    pub fn finished(&self) -> bool {
        self.inner.0.lock().unwrap().finished
    }
    pub fn accept(&self, options: Value) -> bool {
        let (m, c) = &*self.inner;
        let mut s = m.lock().unwrap();
        if s.snapshot["phase"] != "prompt" || s.options.is_some() {
            return false;
        }
        s.options = Some(options);
        c.notify_all();
        true
    }
    pub fn cancel(&self) {
        let (m, c) = &*self.inner;
        m.lock().unwrap().cancelled = true;
        c.notify_all();
        self.link.cancel();
    }
}
