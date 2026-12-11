//! Durable conversation archive. IDs are validated before constructing any path.
use serde_json::{Value, json};
use std::{
    fs,
    io::Write,
    path::{Path, PathBuf},
};

pub fn valid_id(id: &str) -> bool {
    (8..=40).contains(&id.len())
        && id
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}
fn text(v: &Value) -> &str {
    v.as_str().unwrap_or("")
}
fn array(v: &Value) -> &[Value] {
    v.as_array().map(Vec::as_slice).unwrap_or(&[])
}
pub(crate) fn atomic_json(path: &Path, value: &Value) -> Result<(), String> {
    let parent = path.parent().ok_or("无效的存储目录")?;
    fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    let temp = parent.join(format!(".write-{}.json", uuid::Uuid::new_v4().simple()));
    let result = (|| {
        let mut f = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temp)
            .map_err(|e| e.to_string())?;
        f.write_all(&serde_json::to_vec_pretty(value).map_err(|e| e.to_string())?)
            .map_err(|e| e.to_string())?;
        f.sync_all().map_err(|e| e.to_string())?;
        drop(f);
        // MoveFileExW replaces atomically on Windows, unlike std::fs::rename.
        #[cfg(windows)]
        {
            use std::os::windows::ffi::OsStrExt;
            #[link(name = "kernel32")]
            unsafe extern "system" {
                fn MoveFileExW(old: *const u16, new: *const u16, flags: u32) -> i32;
            }
            let old: Vec<u16> = temp.as_os_str().encode_wide().chain(Some(0)).collect();
            let new: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
            if unsafe { MoveFileExW(old.as_ptr(), new.as_ptr(), 1 | 8) } == 0 {
                return Err(std::io::Error::last_os_error().to_string());
            }
        }
        #[cfg(not(windows))]
        fs::rename(&temp, path).map_err(|e| e.to_string())?;
        Ok(())
    })();
    if temp.exists() {
        let _ = fs::remove_file(&temp);
    }
    result
}

pub fn sanitize_record(record: &Value) -> Value {
    let mut result = if record.is_object() {
        record.clone()
    } else {
        json!({})
    };
    let mut meta = record["toolMeta"].as_object().cloned().unwrap_or_default();
    let mut answered: std::collections::HashSet<String> = array(&record["messages"])
        .iter()
        .filter(|m| m["role"] == "tool")
        .map(|m| text(&m["tool_call_id"]).to_owned())
        .collect();
    let mut messages = vec![];
    for message in array(&record["messages"]) {
        if !message.is_object() {
            continue;
        }
        messages.push(message.clone());
        if message["role"] != "assistant" {
            continue;
        }
        for call in array(&message["tool_calls"]) {
            let id = text(&call["id"]);
            if id.is_empty() || !answered.insert(id.to_owned()) {
                continue;
            }
            messages.push(
                json!({"role":"tool","tool_call_id":id,"content":"该命令未执行：对话已中断。"}),
            );
            let mut entry = meta
                .get(id)
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            entry.insert("status".into(), json!("skipped"));
            entry.insert("output".into(), json!("对话已中断，该命令未执行"));
            entry.insert("exitCode".into(), Value::Null);
            meta.insert(id.into(), Value::Object(entry));
        }
    }
    result["messages"] = json!(messages);
    result["toolMeta"] = Value::Object(meta);
    result
}
pub fn record_entries(record: &Value) -> Value {
    let mut entries = vec![];
    for m in array(&record["messages"]) {
        match text(&m["role"]) {
            "user" => {
                entries.push(json!({"role":"user","text":m.get("content").unwrap_or(&json!(""))}))
            }
            "assistant" if !text(&m["content"]).trim().is_empty() => {
                entries.push(json!({"role":"assistant","text":m["content"]}))
            }
            "tool" => {
                let id = text(&m["tool_call_id"]);
                let meta = &record["toolMeta"][id];
                let mut e = json!({"role":"tool","callId":id});
                for (key, default) in [
                    ("command", json!("")),
                    ("explanation", json!("")),
                    ("status", json!("done")),
                    ("output", json!("")),
                    ("exitCode", Value::Null),
                    ("dangerous", json!(false)),
                    ("safe", Value::Null),
                    ("safeReason", json!("")),
                    ("approval", json!("")),
                ] {
                    e[key] = meta.get(key).unwrap_or(&default).clone();
                }
                entries.push(e);
            }
            _ => {}
        }
    }
    json!(entries)
}
pub fn record_summary(r: &Value) -> Value {
    let preview = array(&r["messages"])
        .iter()
        .find(|m| m["role"] == "user" && !text(&m["content"]).trim().is_empty())
        .map(|m| text(&m["content"]).trim().replace('\n', " "))
        .unwrap_or_default();
    let title = if text(&r["title"]).is_empty() {
        if preview.is_empty() {
            "未命名对话".into()
        } else {
            preview.chars().take(60).collect()
        }
    } else {
        text(&r["title"]).to_owned()
    };
    let mut summary = json!({"id":r["id"],"title":title,"preview":preview.chars().take(120).collect::<String>(),"messageCount":array(&r["messages"]).iter().filter(|m|m["role"]=="user" || m["role"]=="assistant").count()});
    for key in ["host", "username", "hostName", "model"] {
        summary[key] = r.get(key).cloned().unwrap_or(json!(""));
    }
    for key in ["port", "createdAt", "updatedAt"] {
        summary[key] = r.get(key).cloned().unwrap_or(json!(0));
    }
    summary
}
#[derive(Clone)]
pub struct ConversationArchive {
    pub directory: PathBuf,
}
impl ConversationArchive {
    pub fn new(base: impl AsRef<Path>) -> Result<Self, String> {
        let directory = base.as_ref().join("conversations");
        fs::create_dir_all(&directory).map_err(|e| e.to_string())?;
        Ok(Self { directory })
    }
    fn path(&self, id: &str) -> Option<PathBuf> {
        valid_id(id).then(|| self.directory.join(format!("{id}.json")))
    }
    pub fn save(&self, record: &Value) -> Result<(), String> {
        let path = self.path(text(&record["id"])).ok_or("无效的对话 ID")?;
        if !record.is_object() {
            return Err("参数无效".into());
        }
        atomic_json(&path, record)
    }
    pub fn get(&self, id: &str) -> Option<Value> {
        let mut r: Value = serde_json::from_slice(&fs::read(self.path(id)?).ok()?).ok()?;
        if !r.is_object() {
            return None;
        }
        if r.get("id").is_none() {
            r["id"] = json!(id)
        }
        Some(r)
    }
    pub fn delete(&self, id: &str) -> bool {
        self.path(id).is_some_and(|p| fs::remove_file(p).is_ok())
    }
    pub fn list(&self, limit: usize) -> Vec<Value> {
        let mut files: Vec<_> = fs::read_dir(&self.directory)
            .into_iter()
            .flatten()
            .flatten()
            .filter_map(|e| {
                let name = e.file_name().to_string_lossy().into_owned();
                let id = name.strip_suffix(".json")?;
                if !valid_id(id) {
                    return None;
                }
                Some((e.metadata().ok()?.modified().ok()?, id.to_owned()))
            })
            .collect();
        files.sort_by(|a, b| b.cmp(a));
        files
            .into_iter()
            .take(limit.min(300))
            .filter_map(|(_, id)| self.get(&id))
            .map(|r| record_summary(&r))
            .collect()
    }
    pub fn to_markdown(&self, r: &Value) -> String {
        let mut s = format!(
            "# {}\n\n- 主机：{} ({}@{}:{})\n- 模型：{}\n",
            r["title"].as_str().unwrap_or("yhShell-Rust 对话"),
            r["hostName"].as_str().or(r["host"].as_str()).unwrap_or(""),
            text(&r["username"]),
            text(&r["host"]),
            r["port"],
            text(&r["model"])
        );
        if let Some(time) = r["createdAt"]
            .as_i64()
            .and_then(|t| chrono::DateTime::from_timestamp(t, 0))
        {
            s.push_str(&format!(
                "- 时间：{}\n",
                time.with_timezone(&chrono::Local)
                    .format("%Y-%m-%d %H:%M:%S")
            ));
        }
        s.push('\n');
        for m in array(&r["messages"]) {
            match text(&m["role"]) {
                "user" => s.push_str(&format!("## 我\n\n{}\n\n", text(&m["content"]))),
                "assistant" if !text(&m["content"]).trim().is_empty() => {
                    s.push_str(&format!("## AI\n\n{}\n\n", text(&m["content"]).trim()))
                }
                "tool" => {
                    let meta = &r["toolMeta"][text(&m["tool_call_id"])];
                    s.push_str(&format!(
                        "### 命令：{}\n\n```\n{}\n```\n\n",
                        meta["command"].as_str().unwrap_or("(未知)"),
                        text(&meta["output"]).trim_end()
                    ));
                }
                _ => {}
            }
        }
        s
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn ids_block_traversal() {
        for id in ["../config", "ABCDabcd", "abcd", "abcdefgh"] {
            assert!(!valid_id(id));
        }
        assert!(valid_id("0123abcdef"));
    }
    #[test]
    fn repair_missing_tools() {
        let r = json!({"messages":[{"role":"assistant","tool_calls":[{"id":"a"},{"id":"b"}]},{"role":"tool","tool_call_id":"b","content":"ok"}]});
        let s = sanitize_record(&r);
        assert_eq!(s["messages"].as_array().unwrap().len(), 3);
        assert_eq!(s["toolMeta"]["a"]["status"], "skipped");
        assert_eq!(sanitize_record(&s), s);
    }
    #[test]
    fn archive_roundtrip() {
        let dir = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
        let a = ConversationArchive::new(&dir).unwrap();
        let r = json!({"id":"12345678","messages":[{"role":"user","content":"你好\n世界"}]});
        a.save(&r).unwrap();
        assert_eq!(a.get("12345678"), Some(r));
        assert_eq!(a.list(300)[0]["preview"], "你好 世界");
        assert!(!a.delete("../../x"));
        assert!(a.delete("12345678"));
        fs::remove_dir_all(dir).unwrap();
    }
}
