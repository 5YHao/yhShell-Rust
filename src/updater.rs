use serde_json::{Value, json};
use std::{
    path::PathBuf,
    time::{Duration, SystemTime, UNIX_EPOCH},
};
const REPO: &str = "5YHao/yhShell-Rust";
pub fn now() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs_f64()
}
fn version(s: &str) -> Option<(u64, u64, u64)> {
    let p: Vec<_> = s.trim_start_matches('v').split('.').collect();
    if p.len() != 3 {
        return None;
    }
    Some((p[0].parse().ok()?, p[1].parse().ok()?, p[2].parse().ok()?))
}
pub fn valid_release_url(s: &str) -> bool {
    if s.contains('\\') || s.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return false;
    }
    let Ok(u) = url::Url::parse(s) else {
        return false;
    };
    let prefix = format!("/{REPO}/releases/tag/");
    u.scheme() == "https"
        && u.host_str() == Some("github.com")
        && u.port().is_none()
        && u.username().is_empty()
        && u.password().is_none()
        && u.query().is_none()
        && u.fragment().is_none()
        && u.path().strip_prefix(&prefix).is_some_and(|tag| {
            !tag.is_empty()
                && !tag.contains('%')
                && tag
                    .split('/')
                    .all(|s| !s.is_empty() && s != "." && s != "..")
        })
}
pub struct Updater {
    path: PathBuf,
    cache: Value,
    state: Value,
}
impl Updater {
    pub fn new(dir: PathBuf) -> Self {
        let path = dir.join("update-cache.json");
        let mut cache: Value = std::fs::read(&path)
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or(json!({}));
        if cache["repo"] != REPO {
            cache = json!({"repo":REPO});
        }
        if cache["release"].is_object()
            && (!valid_release_url(cache["release"]["url"].as_str().unwrap_or(""))
                || version(cache["release"]["version"].as_str().unwrap_or("")).is_none())
        {
            cache["release"] = Value::Null;
        }
        let mut this = Self {
            path,
            cache,
            state: json!({}),
        };
        this.publish(true, None);
        this
    }
    fn publish(&mut self, ok: bool, error: Option<&str>) -> Value {
        let latest = self.cache["release"]["version"].as_str().unwrap_or("");
        let status = if !ok {
            "error"
        } else if latest.is_empty() {
            if self.cache["noRelease"] == true {
                "no_release"
            } else {
                "skipped"
            }
        } else {
            match version(latest).cmp(&version(env!("CARGO_PKG_VERSION"))) {
                std::cmp::Ordering::Greater => "available",
                std::cmp::Ordering::Less => "ahead",
                _ => "latest",
            }
        };
        self.state = json!({"ok":ok,"status":status,"currentVersion":env!("CARGO_PKG_VERSION"),"latestVersion":self.cache["release"]["version"],"release":self.cache["release"],"lastSuccessAt":self.cache["lastSuccessAt"]});
        if let Some(e) = error {
            self.state["error"] = json!(e);
        }
        self.state.clone()
    }
    pub fn state(&self) -> Value {
        self.state.clone()
    }
    pub fn check(&mut self, force: bool) -> Value {
        let t = now();
        if self.cache["retryAfterUntil"].as_f64().unwrap_or(0.) > t {
            return self.state();
        }
        if !force
            && ((self.cache["lastSuccessAt"]
                .as_f64()
                .is_some_and(|n| t - n < 86400.))
                || self.cache["lastFailureAt"]
                    .as_f64()
                    .is_some_and(|n| t - n < 3600.))
        {
            return self.state();
        }
        let result = (|| -> Result<(), String> {
            let c = reqwest::blocking::Client::builder()
                .no_proxy()
                .redirect(reqwest::redirect::Policy::none())
                .connect_timeout(Duration::from_secs(3))
                .timeout(Duration::from_secs(10))
                .build()
                .map_err(|_| "无法初始化更新连接")?;
            let mut q = c
                .get(format!(
                    "https://api.github.com/repos/{REPO}/releases/latest"
                ))
                .header("User-Agent", "yhShell-Rust")
                .header("Accept", "application/vnd.github+json");
            if let Some(etag) = self.cache["etag"].as_str() {
                q = q.header("If-None-Match", etag);
            }
            let r = q.send().map_err(|_| "无法连接 GitHub，请检查网络后重试")?;
            let code = r.status().as_u16();
            if code == 403 || code == 429 {
                let seconds = r
                    .headers()
                    .get("Retry-After")
                    .and_then(|h| h.to_str().ok())
                    .and_then(|s| s.parse::<f64>().ok())
                    .unwrap_or(3600.);
                let reset = r
                    .headers()
                    .get("X-RateLimit-Reset")
                    .and_then(|h| h.to_str().ok())
                    .and_then(|s| s.parse::<f64>().ok())
                    .unwrap_or(0.);
                self.cache["retryAfterUntil"] = json!((t + seconds).max(reset));
                return Err("GitHub 请求频率受限，请稍后重试".into());
            }
            let etag = r
                .headers()
                .get("etag")
                .and_then(|s| s.to_str().ok())
                .map(str::to_owned);
            match code {
                304 => {}
                404 => {
                    self.cache["release"] = Value::Null;
                    self.cache["noRelease"] = json!(true);
                }
                200 => {
                    let v: Value = r.json().map_err(|_| "GitHub 发布信息无效")?;
                    let tag = v["tag_name"].as_str().unwrap_or("");
                    let u = v["html_url"].as_str().unwrap_or("");
                    if version(tag).is_none()
                        || !valid_release_url(u)
                        || v["draft"] != false
                        || v["prerelease"] != false
                    {
                        return Err("GitHub 发布信息无效".into());
                    }
                    self.cache["release"] = json!({"version":tag.trim_start_matches('v'),"url":u,"notes":v["body"].as_str().unwrap_or("").chars().take(20000).collect::<String>(),"publishedAt":v["published_at"]});
                    self.cache["noRelease"] = json!(false);
                }
                _ => return Err("GitHub 更新检查失败".into()),
            }
            if let Some(e) = etag {
                self.cache["etag"] = json!(e);
            }
            self.cache["lastSuccessAt"] = json!(t);
            self.cache["lastFailureAt"] = Value::Null;
            Ok(())
        })();
        if result.is_err() {
            self.cache["lastFailureAt"] = json!(t);
        }
        let _ = crate::history::atomic_json(&self.path, &self.cache);
        self.publish(result.is_ok(), result.as_ref().err().map(String::as_str))
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn release_url_boundary() {
        assert!(valid_release_url(
            "https://github.com/5YHao/yhShell-Rust/releases/tag/v1.2.3"
        ));
        for s in [
            "https://github.com.evil/5YHao/yhShell-Rust/releases/tag/v1",
            "https://user@github.com/5YHao/yhShell-Rust/releases/tag/v1",
            "https://github.com/5YHao/yhShell-Rust/releases/tag/%2e%2e",
            "https://github.com/5YHao/yhShell-Rust/releases/tag/v1?x=1",
        ] {
            assert!(!valid_release_url(s));
        }
    }
}
