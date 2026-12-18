//! Configuration and pywebview-compatible local API contracts.
use crate::history::{
    ConversationArchive, atomic_json, record_entries, record_summary, sanitize_record,
};
use base64::{Engine as _, engine::general_purpose::STANDARD as B64};
use serde_json::{Value, json};
use std::{
    env, fs,
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};
fn s(v: &Value) -> &str {
    v.as_str().unwrap_or("")
}
fn clean(v: &Value, n: usize) -> String {
    let raw = match v {
        Value::String(x) => x.clone(),
        Value::Null => String::new(),
        _ => v.to_string(),
    };
    raw.trim().chars().take(n).collect()
}
fn arr(v: &Value) -> &[Value] {
    v.as_array().map(Vec::as_slice).unwrap_or(&[])
}
fn id() -> String {
    uuid::Uuid::new_v4().simple().to_string()[..12].to_owned()
}
fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}
fn integer(v: &Value, d: i64, min: i64, max: i64) -> Value {
    json!(
        v.as_i64()
            .or_else(|| v.as_f64().map(|v| v as i64))
            .or_else(|| s(v).parse().ok())
            .unwrap_or(d)
            .clamp(min, max)
    )
}
fn truth(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::String(s) => !s.is_empty(),
        Value::Number(n) => n.as_f64() != Some(0.),
        Value::Array(a) => !a.is_empty(),
        Value::Object(o) => !o.is_empty(),
    }
}
fn names(v: &Value) -> Value {
    let mut out = Vec::<String>::new();
    for x in arr(v).iter().take(400) {
        let name = clean(x, 160);
        if !name.is_empty() && !out.contains(&name) {
            out.push(name)
        }
    }
    json!(out)
}
fn default_settings() -> Value {
    json!({"fontSize":13,"fontFamily":"Cascadia Mono, JetBrains Mono, Consolas, monospace","theme":"dark","agentApproval":"confirm","systemPrompt":"","commandTimeout":90,"maxAgentSteps":30,"copyOnSelect":false,"terminalHighlight":true,"terminalHighlightRules":{"error":true,"warning":true,"success":true,"address":true},"modelSyncHours":24,"updateAutoCheck":true,"updateIgnoredVersion":"","zmodemConfirm":false,"zmodemDownloadDir":"","zmodemOverwrite":false})
}
fn normalize_settings(v: &Value) -> Value {
    let mut out = default_settings();
    out["systemPrompt"] = json!(s(&v["systemPrompt"]).trim().chars().take(16000).collect::<String>());
    for (key, d, min, max) in [
        ("fontSize", 13, 9, 28),
        ("commandTimeout", 90, 10, 900),
        ("maxAgentSteps", 30, 1, 30),
        ("modelSyncHours", 24, 0, 720),
    ] {
        out[key] = integer(&v[key], d, min, max)
    }
    for (key, n) in [
        ("fontFamily", 200),
        ("updateIgnoredVersion", 64),
        ("zmodemDownloadDir", 500),
    ] {
        let x = clean(&v[key], n);
        if !x.is_empty() || key == "updateIgnoredVersion" {
            out[key] = json!(x)
        }
    }
    for (key, opts) in [
        ("theme", vec!["dark", "light"]),
        ("agentApproval", vec!["confirm", "safe", "auto"]),
    ] {
        if opts.contains(&s(&v[key])) {
            out[key] = v[key].clone()
        }
    }
    for key in ["copyOnSelect", "zmodemConfirm", "zmodemOverwrite"] {
        out[key] = json!(truth(&v[key]))
    }
    for key in ["terminalHighlight", "updateAutoCheck"] {
        if v[key].is_boolean() {
            out[key] = v[key].clone()
        }
    }
    for key in ["error", "warning", "success", "address"] {
        if v["terminalHighlightRules"][key].is_boolean() {
            out["terminalHighlightRules"][key] = v["terminalHighlightRules"][key].clone()
        }
    }
    out
}
fn defaults() -> Value {
    json!({"version":3,"settings":default_settings(),"hosts":[],"providers":[{"id":id(),"name":"DeepSeek","baseUrl":"https://api.deepseek.com","apiKey":"","temperature":0.3,"maxTokens":2048,"models":[],"modelOptions":[],"lastSync":0}],"activeModel":{"providerId":"","model":""},"snippets":{"groups":[],"overrides":{},"hidden":[]}})
}

// Exact dpapi:<base64> format shared with the Python implementation. Windows
// failures are errors: never silently downgrade a new Windows secret to base64.
#[cfg(windows)]
fn dpapi(raw: &[u8], decrypt: bool) -> Result<Vec<u8>, String> {
    #[repr(C)]
    struct Blob {
        len: u32,
        data: *mut u8,
    }
    #[link(name = "crypt32")]
    unsafe extern "system" {
        fn CryptProtectData(
            input: *const Blob,
            description: *const u16,
            entropy: *const Blob,
            reserved: *mut std::ffi::c_void,
            prompt: *mut std::ffi::c_void,
            flags: u32,
            output: *mut Blob,
        ) -> i32;
        fn CryptUnprotectData(
            input: *const Blob,
            description: *mut *mut u16,
            entropy: *const Blob,
            reserved: *mut std::ffi::c_void,
            prompt: *mut std::ffi::c_void,
            flags: u32,
            output: *mut Blob,
        ) -> i32;
    }
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn LocalFree(ptr: *mut std::ffi::c_void) -> *mut std::ffi::c_void;
    }
    let input = Blob {
        len: raw.len().try_into().map_err(|_| "秘密过长")?,
        data: raw.as_ptr() as *mut u8,
    };
    let mut output = Blob {
        len: 0,
        data: std::ptr::null_mut(),
    };
    let description: Vec<u16> = "yhShell secret\0".encode_utf16().collect();
    let ok = unsafe {
        if decrypt {
            CryptUnprotectData(
                &input,
                std::ptr::null_mut(),
                std::ptr::null(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                1,
                &mut output,
            )
        } else {
            CryptProtectData(
                &input,
                description.as_ptr(),
                std::ptr::null(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                1,
                &mut output,
            )
        }
    };
    if ok == 0 {
        return Err(format!("DPAPI: {}", std::io::Error::last_os_error()));
    }
    let bytes = unsafe { std::slice::from_raw_parts(output.data, output.len as usize).to_vec() };
    unsafe {
        LocalFree(output.data.cast());
    }
    Ok(bytes)
}
pub fn protect(secret: &str) -> Result<String, String> {
    if secret.is_empty() {
        return Ok(String::new());
    }
    #[cfg(windows)]
    {
        Ok(format!(
            "dpapi:{}",
            B64.encode(dpapi(secret.as_bytes(), false)?)
        ))
    }
    #[cfg(not(windows))]
    {
        Ok(format!("b64:{}", B64.encode(secret)))
    }
}
pub fn unprotect(token: &str) -> String {
    try_unprotect(token).unwrap_or_default()
}

fn try_unprotect(token: &str) -> Option<String> {
    if let Some(raw) = token.strip_prefix("b64:") {
        return B64.decode(raw).ok().and_then(|x| String::from_utf8(x).ok());
    }
    if let Some(_raw) = token.strip_prefix("dpapi:") {
        #[cfg(windows)]
        return B64
            .decode(_raw)
            .ok()
            .and_then(|x| dpapi(&x, true).ok())
            .and_then(|x| String::from_utf8(x).ok());
        #[cfg(not(windows))]
        return None;
    }
    Some(token.to_owned())
}

fn host_auth_secret(profile: &Value) -> Option<&'static str> {
    match s(&profile["auth"]) {
        "none" | "agent" => None,
        "key" | "key_mfa" => Some("passphrase"),
        _ => Some("password"),
    }
}

fn host_secret(profile: &Value, key: &str) -> Result<String, String> {
    try_unprotect(s(&profile[key])).ok_or_else(|| {
        let label = if key == "password" { "登录密码" } else { "私钥密码" };
        format!("无法读取已保存的{label}，请编辑主机并重新输入")
    })
}

pub struct Store {
    pub directory: PathBuf,
    pub data: Value,
}
impl Store {
    pub fn new() -> Result<Self, String> {
        let directory = env::var_os("YHSHELL_HOME")
            .filter(|v| !v.is_empty())
            .or_else(|| env::var_os("YHSELL_HOME").filter(|v| !v.is_empty()))
            .map(PathBuf::from)
            .unwrap_or_else(|| {
                env::var_os("APPDATA")
                    .map(PathBuf::from)
                    .unwrap_or_else(|| {
                        env::var_os("HOME")
                            .map(PathBuf::from)
                            .unwrap_or_else(|| PathBuf::from("."))
                            .join(".config")
                    })
                    .join("yhShell-Rust")
            });
        Self::from_directory(directory)
    }
    pub fn from_directory(directory: impl AsRef<Path>) -> Result<Self, String> {
        let mut expanded = directory.as_ref().to_owned();
        if let Some(raw) = expanded.to_str() {
            if raw == "~" || raw.starts_with("~/") || raw.starts_with("~\\") {
                if let Some(home) = env::var_os("USERPROFILE").or_else(|| env::var_os("HOME")) {
                    expanded = PathBuf::from(home).join(raw.get(2..).unwrap_or(""));
                }
            }
        }
        let directory = expanded.as_path();
        let directory = if directory.is_absolute() {
            directory.to_owned()
        } else {
            env::current_dir()
                .map_err(|e| e.to_string())?
                .join(directory)
        };
        fs::create_dir_all(&directory).map_err(|e| e.to_string())?;
        let path = directory.join("config.json");
        let mut store = Self {
            directory,
            data: defaults(),
        };
        if path.exists() {
            match fs::read(&path)
                .map_err(|e| e.to_string())
                .and_then(|b| serde_json::from_slice::<Value>(&b).map_err(|e| e.to_string()))
            {
                Ok(raw) => store.data = Self::normalize(&raw),
                Err(_) => {
                    fs::rename(
                        &path,
                        path.with_file_name(format!("config.json.broken-{}-{}", now(), id())),
                    )
                    .map_err(|e| format!("备份损坏配置失败：{e}"))?;
                }
            }
        }
        store.persist()?;
        Ok(store)
    }
    pub fn persist(&self) -> Result<(), String> {
        atomic_json(&self.directory.join("config.json"), &self.data)
    }
    pub fn settings(&self) -> Value {
        self.data["settings"].clone()
    }
    fn normalize(raw: &Value) -> Value {
        let mut data = defaults();
        data["settings"] = normalize_settings(&raw["settings"]);
        let mut hosts = vec![];
        for p in arr(&raw["hosts"]) {
            let host = clean(&p["host"], 255);
            if host.is_empty() {
                continue;
            }
            let hid = clean(&p["id"], 40);
            let name = clean(&p["name"], 80);
            hosts.push(json!({"id":if hid.is_empty(){id()}else{hid},"name":if name.is_empty(){host.clone()}else{name},"host":host,"port":integer(&p["port"],22,1,65535),"username":clean(&p["username"],80),"auth":auth(&p["auth"]),"password":s(&p["password"]),"keyPath":clean(&p["keyPath"],500),"passphrase":s(&p["passphrase"]),"skipHostKeyVerification":p["skipHostKeyVerification"].as_bool().unwrap_or(false),"lastUsed":integer(&p["lastUsed"],0,0,i64::MAX)}))
        }
        data["hosts"] = json!(hosts);
        let mut providers = vec![];
        let mut legacy = std::collections::HashMap::new();
        for p in arr(&raw["providers"]) {
            let mut input = p.clone();
            if input.is_object() {
                input["apiKey"] = json!("")
            }
            if let Ok(mut normalized) = provider(&input, None) {
                let pid = clean(&p["id"], 40);
                normalized["id"] = json!(if pid.is_empty()
                    || providers.iter().any(|x: &Value| x["id"] == pid)
                {
                    id()
                } else {
                    pid
                });
                normalized["apiKey"] = json!(s(&p["apiKey"]));
                providers.push(normalized)
            }
        }
        if providers.is_empty() {
            for p in arr(&raw["models"]) {
                let name = clean(&p["model"], 160);
                if name.is_empty() {
                    continue;
                }
                let mut input = p.clone();
                if input.is_object() {
                    input["apiKey"] = json!("")
                }
                if let Ok(mut normalized) = provider(&input, None) {
                    let existing = providers.iter().position(|x| {
                        x["baseUrl"] == normalized["baseUrl"] && s(&x["apiKey"]) == s(&p["apiKey"])
                    });
                    let idx = if let Some(idx) = existing {
                        idx
                    } else {
                        normalized["id"] = json!(if s(&p["id"]).is_empty() {
                            id()
                        } else {
                            clean(&p["id"], 40)
                        });
                        normalized["apiKey"] = json!(s(&p["apiKey"]));
                        providers.push(normalized);
                        providers.len() - 1
                    };
                    for field in ["models", "modelOptions"] {
                        if !arr(&providers[idx][field]).contains(&json!(name)) {
                            providers[idx][field]
                                .as_array_mut()
                                .unwrap()
                                .push(json!(name))
                        }
                    }
                    legacy.insert(
                        s(&p["id"]).to_owned(),
                        format!("{}::{name}", s(&providers[idx]["id"])),
                    );
                }
            }
        }
        if !providers.is_empty() {
            data["providers"] = json!(providers)
        }
        for p in data["providers"].as_array_mut().unwrap() {
            if p["baseUrl"] == "https://api.deepseek.com"
                && s(&p["apiKey"]).is_empty()
                && p["lastSync"] == 0
                && p["models"] == json!(["deepseek-chat"])
                && p["modelOptions"] == json!(["deepseek-chat"])
            {
                p["models"] = json!([]);
                p["modelOptions"] = json!([])
            }
        }
        data["activeModel"] = raw["activeModel"].clone();
        if !data["activeModel"].is_object()
            || s(&data["activeModel"]["providerId"]).is_empty()
            || s(&data["activeModel"]["model"]).is_empty()
        {
            let old = s(&raw["activeModelId"]);
            let reference = legacy.get(old).map(String::as_str).unwrap_or(old);
            let (p, m) = reference.split_once("::").unwrap_or(("", ""));
            data["activeModel"] = json!({"providerId":p,"model":m})
        }
        data["snippets"] = normalize_snippets(&raw["snippets"]);
        let mut store = Self {
            directory: PathBuf::new(),
            data,
        };
        store.fix_active();
        store.data
    }
    fn fix_active(&mut self) {
        let pid = s(&self.data["activeModel"]["providerId"]);
        let name = s(&self.data["activeModel"]["model"]);
        let same = arr(&self.data["providers"]).iter().find(|p| p["id"] == pid);
        let selected = same
            .filter(|p| arr(&p["models"]).contains(&json!(name)))
            .map(|p| (p["id"].clone(), json!(name)))
            .or_else(|| {
                same.filter(|p| !arr(&p["models"]).is_empty())
                    .map(|p| (p["id"].clone(), p["models"][0].clone()))
            })
            .or_else(|| {
                arr(&self.data["providers"])
                    .iter()
                    .find(|p| !arr(&p["models"]).is_empty())
                    .map(|p| (p["id"].clone(), p["models"][0].clone()))
            });
        self.data["activeModel"] = match selected {
            Some((p, m)) => json!({"providerId":p,"model":m}),
            None => json!({"providerId":"","model":""}),
        };
    }
    fn saved_host(&self, id: &str) -> Result<&Value, String> {
        arr(&self.data["hosts"])
            .iter()
            .find(|p| p["id"] == id)
            .ok_or_else(|| "主机不存在".into())
    }
    pub fn host_profile(&self, id: &str) -> Result<Value, String> {
        let mut p = self.saved_host(id)?.clone();
        let selected = host_auth_secret(&p);
        for key in ["password", "passphrase"] {
            p[key] = if selected == Some(key) {
                json!(host_secret(&p, key)?)
            } else {
                json!("")
            };
        }
        Ok(p)
    }
    pub fn fill_host_test_secret(&self, id: &str, profile: &mut Value) -> Result<(), String> {
        let saved = self.saved_host(id)?;
        if let Some(key) = host_auth_secret(profile) {
            if s(&profile[key]).is_empty()
                && ["host", "port", "username"].iter().all(|&k| profile[k] == saved[k])
                && (key != "passphrase" || profile["keyPath"] == saved["keyPath"])
            {
                profile[key] = json!(host_secret(saved, key)?);
            }
        }
        Ok(())
    }
    pub fn provider_key(&self, id: &str) -> Result<String, String> {
        arr(&self.data["providers"])
            .iter()
            .find(|p| p["id"] == id)
            .map(|p| unprotect(s(&p["apiKey"])))
            .ok_or("供应商不存在".into())
    }
    pub fn model(&self, id: &str) -> Result<Value, String> {
        let (pid, name) = if id.is_empty() {
            (
                s(&self.data["activeModel"]["providerId"]),
                s(&self.data["activeModel"]["model"]),
            )
        } else {
            id.split_once("::").ok_or("模型不存在")?
        };
        let p = arr(&self.data["providers"])
            .iter()
            .find(|p| p["id"] == pid && arr(&p["models"]).contains(&json!(name)))
            .ok_or("请先选择模型")?;
        Ok(
            json!({"id":format!("{pid}::{name}"),"providerId":pid,"providerName":p["name"],"name":name,"model":name,"baseUrl":p["baseUrl"],"apiKey":unprotect(s(&p["apiKey"])),"temperature":p["temperature"],"maxTokens":p["maxTokens"]}),
        )
    }
    pub fn touch_host(&mut self, id: &str) -> Result<(), String> {
        if let Some(p) = self.data["hosts"]
            .as_array_mut()
            .unwrap()
            .iter_mut()
            .find(|p| p["id"] == id)
        {
            p["lastUsed"] = json!(now());
            self.persist()?
        }
        Ok(())
    }
    pub fn public_state(&self) -> Value {
        let mut models = vec![];
        let mut providers = vec![];
        for p in arr(&self.data["providers"]) {
            let key = unprotect(s(&p["apiKey"]));
            let hint = if key.chars().count() >= 8 {
                format!(
                    "••••{}",
                    key.chars()
                        .skip(key.chars().count() - 4)
                        .collect::<String>()
                )
            } else if key.is_empty() {
                String::new()
            } else {
                "••••".into()
            };
            let mut public = p.clone();
            public.as_object_mut().unwrap().remove("apiKey");
            public["hasKey"] = json!(!key.is_empty());
            public["keyHint"] = json!(hint);
            public["isActive"] = json!(
                p["id"] == self.data["activeModel"]["providerId"]
                    && arr(&p["models"]).contains(&self.data["activeModel"]["model"])
            );
            for name in arr(&p["models"]) {
                models.push(json!({"id":format!("{}::{}",s(&p["id"]),s(name)),"providerId":p["id"],"providerName":p["name"],"name":name,"label":if arr(&p["models"]).len()>1{format!("{} · {}",s(&p["name"]),s(name))}else{s(&p["name"]).to_owned()},"model":name,"baseUrl":p["baseUrl"],"hasKey":!key.is_empty(),"keyHint":hint,"isActive":p["id"]==self.data["activeModel"]["providerId"]&&name==&self.data["activeModel"]["model"]}))
            }
            providers.push(public)
        }
        let mut hosts: Vec<Value> = arr(&self.data["hosts"])
            .iter()
            .map(|p| {
                let mut p = p.clone();
                p["hasPassword"] = json!(!s(&p["password"]).is_empty());
                p["hasPassphrase"] = json!(!s(&p["passphrase"]).is_empty());
                p.as_object_mut().unwrap().remove("password");
                p.as_object_mut().unwrap().remove("passphrase");
                p
            })
            .collect();
        hosts.sort_by_key(|p| std::cmp::Reverse(p["lastUsed"].as_u64().unwrap_or(0)));
        let active = &self.data["activeModel"];
        json!({"settings":self.settings(),"models":models,"providers":providers,"hosts":hosts,"activeModelId":if s(&active["providerId"]).is_empty(){String::new()}else{format!("{}::{}",s(&active["providerId"]),s(&active["model"]))},"appName":"yhShell-Rust","configDir":self.directory})
    }
    pub fn snippets(&self) -> Value {
        merged_groups(&self.data["snippets"])
    }
    pub fn dispatch(&mut self, method: &str, args: &[Value]) -> Option<Result<Value, String>> {
        let p = args.first().cloned().unwrap_or(Value::Null);
        let arg = |n: usize| args.get(n).cloned().unwrap_or(Value::Null);
        let supported = [
            "save_settings",
            "save_host",
            "delete_host",
            "save_provider",
            "delete_provider",
            "set_provider_models",
            "set_active_model",
            "reveal_secret",
            "snippet_save_group",
            "snippet_delete_group",
            "snippet_save",
            "snippet_delete",
            "snippet_reset",
            "conversation_list",
            "conversation_get",
            "conversation_delete",
            "conversation_export",
        ];
        if !supported.contains(&method) {
            return None;
        }
        let old = self.data.clone();
        let result = (|| -> Result<Value, String> {
            let mut response = json!({"ok":true});
            match method {
                "save_settings" => {
                    let mut settings = self.settings();
                    if let Some(map) = p.as_object() {
                        settings.as_object_mut().unwrap().extend(map.clone())
                    }
                    self.data["settings"] = normalize_settings(&settings);
                    response["settings"] = self.settings();
                }
                "save_host" => {
                    if !p.is_object() {
                        return Err("参数无效".into());
                    }
                    let host = clean(&p["host"], 255);
                    let user = clean(&p["username"], 80);
                    if host.is_empty() {
                        return Err("请填写主机地址".into());
                    }
                    if user.is_empty() {
                        return Err("请填写用户名".into());
                    }
                    let list = self.data["hosts"].as_array_mut().unwrap();
                    let idx = list.iter().position(|x| x["id"] == p["id"]);
                    let existing = idx.map(|i| list[i].clone()).unwrap_or(Value::Null);
                    let hid = if idx.is_some() {
                        s(&existing["id"]).to_owned()
                    } else {
                        id()
                    };
                    let name = clean(&p["name"], 80);
                    let secret = |key: &str| -> Result<String, String> {
                        if !s(&p[key]).is_empty() {
                            protect(s(&p[key]))
                        } else {
                            Ok(s(&existing[key]).to_owned())
                        }
                    };
                    let profile = json!({"id":hid,"name":if name.is_empty(){format!("{user}@{host}")}else{name},"host":host,"port":integer(&p["port"],22,1,65535),"username":user,"auth":auth(&p["auth"]),"password":secret("password")?,"passphrase":secret("passphrase")?,"keyPath":clean(&p["keyPath"],500),"skipHostKeyVerification":p["skipHostKeyVerification"].as_bool().unwrap_or(false),"lastUsed":existing.get("lastUsed").cloned().unwrap_or_else(||integer(&p["lastUsed"],0,0,i64::MAX))});
                    if let Some(i) = idx {
                        list[i] = profile
                    } else {
                        list.push(profile)
                    }
                    response["hostId"] = json!(hid);
                    response["hosts"] = self.public_state()["hosts"].clone();
                }
                "delete_host" => {
                    self.data["hosts"]
                        .as_array_mut()
                        .unwrap()
                        .retain(|x| x["id"] != p);
                    response["hosts"] = self.public_state()["hosts"].clone();
                }
                "save_provider" => {
                    let list = self.data["providers"].as_array_mut().unwrap();
                    let idx = list.iter().position(|x| x["id"] == p["id"]);
                    let existing = idx.map(|i| list[i].clone());
                    let profile = provider(&p, existing.as_ref())?;
                    let pid = profile["id"].clone();
                    if let Some(i) = idx {
                        list[i] = profile
                    } else {
                        list.push(profile)
                    }
                    self.fix_active();
                    response = self.public_state();
                    response["ok"] = json!(true);
                    response["providerId"] = pid;
                }
                "delete_provider" => {
                    self.data["providers"]
                        .as_array_mut()
                        .unwrap()
                        .retain(|x| x["id"] != p);
                    if arr(&self.data["providers"]).is_empty() {
                        self.data["providers"] = defaults()["providers"].clone()
                    }
                    self.fix_active();
                    response = self.public_state();
                    response["ok"] = json!(true);
                }
                "set_provider_models" => {
                    let provider = self.data["providers"]
                        .as_array_mut()
                        .unwrap()
                        .iter_mut()
                        .find(|x| x["id"] == p)
                        .ok_or("供应商不存在")?;
                    provider["models"] = names(&arg(1));
                    if arg(2).is_array() {
                        provider["modelOptions"] = names(&arg(2))
                    }
                    join_options(provider);
                    self.fix_active();
                    response = self.public_state();
                    response["ok"] = json!(true);
                }
                "set_active_model" => {
                    if let Ok(model) = self.model(s(&p)) {
                        self.data["activeModel"] =
                            json!({"providerId":model["providerId"],"model":model["model"]})
                    }
                    response = self.public_state();
                    response["ok"] = json!(true);
                }
                "reveal_secret" => {
                    let item = arg(1);
                    let value = match s(&p) {
                        "provider" | "model" => self
                            .provider_key(
                                s(&item).split_once("::").map(|x| x.0).unwrap_or(s(&item)),
                            )
                            .unwrap_or_default(),
                        "host-password" => host_secret(self.saved_host(s(&item))?, "password")?,
                        "host-passphrase" => host_secret(self.saved_host(s(&item))?, "passphrase")?,
                        _ => String::new(),
                    };
                    return Ok(json!({"ok":true,"value":value}));
                }
                "snippet_save_group" => {
                    if !p.is_object() {
                        return Err("参数无效".into());
                    }
                    let name = clean(&p["name"], 80);
                    if name.is_empty() {
                        return Err("请填写分组名称".into());
                    }
                    let groups = self.data["snippets"]["groups"].as_array_mut().unwrap();
                    let gid = if s(&p["id"]).is_empty() {
                        id()
                    } else {
                        clean(&p["id"], 40)
                    };
                    let idx = groups
                        .iter()
                        .position(|g| g["id"] == gid)
                        .unwrap_or_else(|| {
                            groups.push(json!({"id":gid,"name":name,"description":"","items":[]}));
                            groups.len() - 1
                        });
                    groups[idx]["name"] = json!(name);
                    let desc = clean(&p["description"], 200);
                    if !desc.is_empty() {
                        groups[idx]["description"] = json!(desc)
                    }
                    response["groupId"] = json!(gid);
                }
                "snippet_delete_group" => {
                    let gid = p
                        .get("groupId")
                        .or_else(|| p.get("id"))
                        .cloned()
                        .unwrap_or(Value::Null);
                    self.data["snippets"]["groups"]
                        .as_array_mut()
                        .unwrap()
                        .retain(|g| g["id"] != gid);
                }
                "snippet_save" => {
                    if !p.is_object() {
                        return Err("参数无效".into());
                    }
                    let command = clean(&p["command"], 500);
                    if command.is_empty() {
                        return Err("请填写命令".into());
                    }
                    let mut sid = clean(&p["id"], 60);
                    let name = clean(&p["name"], 80);
                    let note = clean(&p["note"], 300);
                    if truth(&p["builtin"]) {
                        if sid.is_empty() {
                            return Err("内置指令缺少 ID".into());
                        }
                        self.data["snippets"]["overrides"][&sid] = json!({"name":if name.is_empty(){command.chars().take(40).collect::<String>()}else{name},"command":command,"note":note});
                        self.data["snippets"]["hidden"]
                            .as_array_mut()
                            .unwrap()
                            .retain(|x| x != &sid);
                    } else {
                        let groups = self.data["snippets"]["groups"].as_array_mut().unwrap();
                        let target=groups.iter().position(|g|g["id"]==p["groupId"]).unwrap_or_else(||{let name=clean(&p["groupName"],80);groups.push(json!({"id":id(),"name":if name.is_empty(){"我的指令".into()}else{name},"description":"","items":[]}));groups.len()-1});
                        let existing = groups
                            .iter()
                            .flat_map(|g| arr(&g["items"]))
                            .find(|x| x["id"] == sid)
                            .cloned();
                        if existing.is_none() {
                            sid = id()
                        }
                        for g in groups.iter_mut() {
                            g["items"]
                                .as_array_mut()
                                .unwrap()
                                .retain(|x| x["id"] != sid)
                        }
                        let name = if !name.is_empty() {
                            name
                        } else {
                            existing
                                .as_ref()
                                .map(|x| s(&x["name"]).to_owned())
                                .filter(|x| !x.is_empty())
                                .unwrap_or_else(|| command.chars().take(40).collect())
                        };
                        groups[target]["items"]
                            .as_array_mut()
                            .unwrap()
                            .push(json!({"id":sid,"name":name,"command":command,"note":note}));
                    }
                    response["id"] = json!(sid);
                }
                "snippet_delete" => {
                    if !p.is_object() {
                        return Err("参数无效".into());
                    }
                    let sid = clean(&p["id"], 60);
                    if sid.is_empty() {
                        return Err("缺少指令 ID".into());
                    }
                    if truth(&p["builtin"]) {
                        self.data["snippets"]["overrides"]
                            .as_object_mut()
                            .unwrap()
                            .remove(&sid);
                        if !arr(&self.data["snippets"]["hidden"]).contains(&json!(sid)) {
                            self.data["snippets"]["hidden"]
                                .as_array_mut()
                                .unwrap()
                                .push(json!(sid))
                        }
                    } else {
                        for g in self.data["snippets"]["groups"].as_array_mut().unwrap() {
                            g["items"]
                                .as_array_mut()
                                .unwrap()
                                .retain(|x| x["id"] != sid)
                        }
                    }
                }
                "snippet_reset" => {
                    self.data["snippets"]["overrides"] = json!({});
                    self.data["snippets"]["hidden"] = json!([]);
                }
                "conversation_list"
                | "conversation_get"
                | "conversation_delete"
                | "conversation_export" => {
                    let archive = ConversationArchive::new(&self.directory)?;
                    return match method {
                        "conversation_list" => {
                            Ok(json!({"ok":true,"conversations":archive.list(300)}))
                        }
                        "conversation_delete" => {
                            Ok(json!({"ok":true,"deleted":archive.delete(s(&p))}))
                        }
                        _ => {
                            let record = archive.get(s(&p)).ok_or("历史对话不存在或已被删除")?;
                            if method == "conversation_get" {
                                let record = sanitize_record(&record);
                                let mut meta = record_summary(&record);
                                meta.as_object_mut().unwrap().remove("preview");
                                Ok(
                                    json!({"ok":true,"conversation":meta,"entries":record_entries(&record)}),
                                )
                            } else {
                                let path = archive.directory.join(format!("{}.md", s(&p)));
                                fs::write(&path, archive.to_markdown(&record))
                                    .map_err(|e| format!("导出失败：{e}"))?;
                                Ok(json!({"ok":true,"path":path}))
                            }
                        }
                    };
                }
                _ => unreachable!(),
            }
            if method.starts_with("snippet_") {
                response["snippets"] = self.snippets()
            }
            self.persist()?;
            Ok(response)
        })();
        if result.is_err() {
            self.data = old
        }
        Some(result)
    }
    pub fn sync_provider_models(
        &mut self,
        pid: &str,
        models: &Value,
        last_sync: Option<u64>,
    ) -> Result<bool, String> {
        let refreshed = names(models);
        if arr(&refreshed).is_empty() {
            return Ok(false);
        }
        let p = self.data["providers"]
            .as_array_mut()
            .unwrap()
            .iter_mut()
            .find(|p| p["id"] == pid)
            .ok_or("供应商不存在")?;
        let previous_options = p["modelOptions"].clone();
        p["modelOptions"] = refreshed;
        join_options(p);
        let changed = p["modelOptions"] != previous_options;
        p["lastSync"] = json!(last_sync.unwrap_or_else(now));
        self.fix_active();
        self.persist()?;
        Ok(changed)
    }
}
fn auth(v: &Value) -> &str {
    match s(v) {
        "none" => "none",
        "password_mfa" => "password_mfa",
        "key" => "key",
        "key_mfa" => "key_mfa",
        "agent" => "agent",
        _ => "password",
    }
}
fn join_options(p: &mut Value) {
    for model in arr(&p["models"]).to_vec() {
        if !arr(&p["modelOptions"]).contains(&model) {
            p["modelOptions"].as_array_mut().unwrap().push(model)
        }
    }
}
fn provider(p: &Value, existing: Option<&Value>) -> Result<Value, String> {
    if !p.is_object() {
        return Err("参数无效".into());
    }
    let null = Value::Null;
    let old = existing.unwrap_or(&null);
    let url = clean(&p["baseUrl"], 500).trim_end_matches('/').to_owned();
    if !url.starts_with("http://") && !url.starts_with("https://") {
        return Err("Base URL 必须以 http:// 或 https:// 开头".into());
    }
    let mut name = clean(&p["name"], 80);
    if name.is_empty() {
        name = s(&old["name"]).to_owned()
    }
    if name.is_empty() {
        name = url
            .split("://")
            .nth(1)
            .unwrap_or(&url)
            .split('/')
            .next()
            .unwrap_or(&url)
            .to_owned()
    }
    let t = p["temperature"]
        .as_f64()
        .or_else(|| s(&p["temperature"]).parse().ok())
        .filter(|v| v.is_finite())
        .unwrap_or_else(|| old["temperature"].as_f64().unwrap_or(0.3))
        .clamp(0., 2.);
    let key = if truth(&p["clearKey"]) {
        String::new()
    } else if !s(&p["apiKey"]).trim().is_empty() {
        protect(s(&p["apiKey"]).trim())?
    } else {
        s(&old["apiKey"]).to_owned()
    };
    let mut out = json!({"id":existing.map(|x|s(&x["id"]).to_owned()).unwrap_or_else(id),"name":name,"baseUrl":url,"apiKey":key,"temperature":t,"maxTokens":integer(&p["maxTokens"],old["maxTokens"].as_i64().unwrap_or(2048),64,32768),"models":if p["models"].is_array(){names(&p["models"])}else{old.get("models").cloned().unwrap_or(json!([]))},"modelOptions":if p["modelOptions"].is_array(){names(&p["modelOptions"])}else{old.get("modelOptions").cloned().unwrap_or(json!([]))},"lastSync":integer(&p["lastSync"],old["lastSync"].as_i64().unwrap_or(0),0,i64::MAX)});
    join_options(&mut out);
    Ok(out)
}
fn normalize_snippets(v: &Value) -> Value {
    let mut groups = vec![];
    for g in arr(&v["groups"]) {
        let name = clean(&g["name"], 80);
        if name.is_empty() {
            continue;
        }
        let mut items = vec![];
        for x in arr(&g["items"]) {
            let command = clean(&x["command"], 500);
            if command.is_empty() {
                continue;
            }
            let name = clean(&x["name"], 80);
            let sid = clean(&x["id"], 40);
            items.push(json!({"id":if sid.is_empty(){id()}else{sid},"name":if name.is_empty(){command.chars().take(40).collect::<String>()}else{name},"command":command,"note":clean(&x["note"],300)}))
        }
        let gid = clean(&g["id"], 40);
        groups.push(json!({"id":if gid.is_empty(){id()}else{gid},"name":name,"description":clean(&g["description"],200),"items":items}));
    }
    let mut overrides = json!({});
    if let Some(map) = v["overrides"].as_object() {
        for (key, p) in map {
            let key = clean(&json!(key), 60);
            if key.is_empty() || !p.is_object() {
                continue;
            }
            let mut patch = json!({});
            for field in ["name", "command", "note"] {
                if p.get(field).is_some() {
                    patch[field] = json!(clean(&p[field], 500))
                }
            }
            if patch.as_object().is_some_and(|m| !m.is_empty()) {
                overrides[key] = patch
            }
        }
    }
    let mut hidden = vec![];
    for x in arr(&v["hidden"]) {
        let x = clean(x, 60);
        if !x.is_empty() && !hidden.contains(&x) {
            hidden.push(x)
        }
    }
    json!({"groups":groups,"overrides":overrides,"hidden":hidden})
}
pub fn extract_variables(template: &str) -> Vec<String> {
    let mut out = vec![];
    let mut current = None;
    for c in template.chars() {
        match c {
            '<' => current = Some(String::new()),
            '>' => {
                if let Some(raw) = current.take() {
                    if (1..=40).contains(&raw.chars().count()) {
                        let name = raw.trim().to_owned();
                        if !name.is_empty() && !out.contains(&name) {
                            out.push(name)
                        }
                    }
                }
            }
            '\r' | '\n' => current = None,
            _ => {
                if let Some(raw) = current.as_mut() {
                    raw.push(c)
                }
            }
        }
    }
    out
}
pub fn render_command(template: &str, values: &Value) -> String {
    let mut out = template.to_owned();
    for name in extract_variables(template) {
        let value = clean(&values[&name], usize::MAX);
        if !value.is_empty() {
            out = out.replace(&format!("<{name}>"), &value)
        }
    }
    out
}
pub fn merged_groups(config: &Value) -> Value {
    let mut groups: Value = serde_json::from_str(include_str!("../assets/snippets.json"))
        .expect("bundled snippets JSON");
    for g in groups.as_array_mut().unwrap() {
        g["builtin"] = json!(true);
        let items = g["items"].as_array_mut().unwrap();
        items.retain(|x| !arr(&config["hidden"]).contains(&x["id"]));
        for x in items {
            let patch = &config["overrides"][s(&x["id"])];
            x["builtin"] = json!(true);
            x["edited"] = json!(patch.is_object());
            if patch.is_object() {
                for field in ["name", "command", "note"] {
                    let value = clean(&patch[field], usize::MAX);
                    if !value.is_empty() || (field == "note" && patch.get(field).is_some()) {
                        x[field] = json!(value)
                    }
                }
                x["variables"] = json!(extract_variables(s(&x["command"])));
            }
        }
    }
    for group in arr(&config["groups"]) {
        let mut g = group.clone();
        g["builtin"] = json!(false);
        for x in g["items"].as_array_mut().unwrap() {
            x["variables"] = json!(extract_variables(s(&x["command"])));
            x["builtin"] = json!(false);
            x["favorite"] = json!(false);
            x["edited"] = json!(false)
        }
        groups.as_array_mut().unwrap().push(g)
    }
    groups
}
#[cfg(test)]
mod tests {
    use super::*;
    fn store() -> Store {
        Store::from_directory(env::temp_dir().join(format!("yhshell-test-{}", id()))).unwrap()
    }
    #[test]
    fn host_key_verification_opt_out_is_explicit_and_persisted() {
        let mut st = store();
        let mut profile = json!({"host":"localhost", "username":"test", "auth":"none"});
        let saved = st.dispatch("save_host", &[profile.clone()]).unwrap().unwrap();
        let host_id = saved["hostId"].as_str().unwrap();
        assert_eq!(st.host_profile(host_id).unwrap()["skipHostKeyVerification"], false);
        profile["id"] = json!(host_id);
        profile["skipHostKeyVerification"] = json!(true);
        st.dispatch("save_host", &[profile.clone()]).unwrap().unwrap();
        let reloaded = Store::from_directory(st.directory.clone()).unwrap();
        assert_eq!(reloaded.host_profile(host_id).unwrap()["skipHostKeyVerification"], true);
        profile["skipHostKeyVerification"] = json!(false);
        st.dispatch("save_host", &[profile]).unwrap().unwrap();
        assert_eq!(st.host_profile(host_id).unwrap()["skipHostKeyVerification"], false);
        fs::remove_dir_all(st.directory).unwrap();
    }
    #[test]
    fn legacy_models_migrate_without_reencrypt() {
        let raw = json!({"version":1,"models":[{"id":"one","name":"旧供应商","baseUrl":"https://example.com/v1","model":"alpha","apiKey":"b64:c2VjcmV0"},{"id":"two","baseUrl":"https://example.com/v1","model":"beta","apiKey":"b64:c2VjcmV0"}],"activeModelId":"two"});
        let normalized = Store::normalize(&raw);
        assert_eq!(arr(&normalized["providers"]).len(), 1);
        assert_eq!(normalized["providers"][0]["apiKey"], "b64:c2VjcmV0");
        assert_eq!(normalized["activeModel"]["model"], "beta");
        assert_eq!(
            normalized["providers"][0]["models"],
            json!(["alpha", "beta"])
        );
    }
    #[test]
    fn malformed_config_is_backed_up() {
        let dir = env::temp_dir().join(format!("yhshell-corrupt-{}", id()));
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("config.json"), "not json").unwrap();
        let st = Store::from_directory(&dir).unwrap();
        assert_eq!(st.data["version"], 3);
        assert!(fs::read_dir(&dir).unwrap().flatten().any(|e| {
            e.file_name()
                .to_string_lossy()
                .starts_with("config.json.broken-")
        }));
        fs::remove_dir_all(dir).unwrap();
    }
    #[test]
    fn hidden_builtins_and_empty_notes() {
        let groups = merged_groups(
            &json!({"hidden":["k8s-pods-all"],"overrides":{"k8s-nodes":{"note":""}}}),
        );
        assert_eq!(
            arr(&groups)
                .iter()
                .map(|g| arr(&g["items"]).len())
                .sum::<usize>(),
            127
        );
        let nodes = arr(&groups[0]["items"])
            .iter()
            .find(|x| x["id"] == "k8s-nodes")
            .unwrap();
        assert_eq!(nodes["note"], "");
        assert_eq!(nodes["edited"], true);
    }
    #[test]
    fn secret_roundtrip() {
        let token = protect("中文-p@ss").unwrap();
        assert_ne!(token, "中文-p@ss");
        assert_eq!(unprotect(&token), "中文-p@ss");
        assert_eq!(unprotect("b64:!!!"), "");
        assert_eq!(unprotect("legacy"), "legacy");
    }
    #[test]
    fn settings_bounds() {
        let s = normalize_settings(
            &json!({"fontSize":100,"commandTimeout":"12","theme":"invalid","terminalHighlightRules":{"error":false}}),
        );
        assert_eq!(s["fontSize"], 28);
        assert_eq!(s["commandTimeout"], 12);
        assert_eq!(s["theme"], "dark");
        assert_eq!(s["terminalHighlightRules"]["error"], false);
    }
    #[test]
    fn system_prompt_settings() {
        assert_eq!(normalize_settings(&json!({}))["systemPrompt"], "");
        assert_eq!(normalize_settings(&json!({"systemPrompt": null}))["systemPrompt"], "");
        let prompt = "使用中文回答。\n优先给出排查步骤。";
        let settings = normalize_settings(&json!({"systemPrompt": prompt}));
        assert_eq!(settings["systemPrompt"], prompt);
        assert_eq!(normalize_settings(&settings)["systemPrompt"], prompt);
        assert_eq!(normalize_settings(&json!({"systemPrompt": "  \n  "}))["systemPrompt"], "");
        let long = normalize_settings(&json!({"systemPrompt": "中".repeat(16001)}));
        assert_eq!(s(&long["systemPrompt"]).chars().count(), 16000);
    }
    #[test]
    fn snippets_complete_and_render() {
        let groups = merged_groups(&json!({}));
        assert_eq!(
            arr(&groups)
                .iter()
                .map(|g| arr(&g["items"]).len())
                .sum::<usize>(),
            128
        );
        assert_eq!(extract_variables("<甲> <甲> <乙>"), vec!["甲", "乙"]);
        assert_eq!(
            render_command("ls <目录>", &json!({"目录":" /tmp "})),
            "ls /tmp"
        );
    }
    #[test]
    fn host_secrets_not_public() {
        let mut st = store();
        let r = st
            .dispatch(
                "save_host",
                &[json!({"host":"localhost","username":"root","password":"secret"})],
            )
            .unwrap()
            .unwrap();
        let hid = s(&r["hostId"]);
        assert_eq!(st.host_profile(hid).unwrap()["password"], "secret");
        assert!(!st.public_state().to_string().contains("secret"));
        assert!(
            st.data["hosts"][0]["password"]
                .as_str()
                .unwrap()
                .starts_with(if cfg!(windows) { "dpapi:" } else { "b64:" })
        );
        fs::remove_dir_all(st.directory).unwrap();
    }
    #[test]
    fn unreadable_host_password_can_be_replaced() {
        let mut st = store();
        st.data["hosts"] = json!([{"id":"host","host":"localhost","port":22,"username":"test",
            "auth":"password","password":"dpapi:!invalid!","passphrase":"dpapi:!unused!"}]);
        assert_eq!(st.public_state()["hosts"][0]["hasPassword"], true);
        assert!(st.host_profile("host").unwrap_err().contains("重新输入"));
        let mut test = json!({"host":"localhost","port":22,"username":"test","auth":"password"});
        assert!(st.fill_host_test_secret("host", &mut test).is_err());
        test["password"] = json!(" 密码 ");
        st.fill_host_test_secret("host", &mut test).unwrap();
        assert_eq!(test["password"], " 密码 ");

        test["id"] = json!("host");
        st.dispatch("save_host", &[test]).unwrap().unwrap();
        assert_eq!(st.host_profile("host").unwrap()["password"], " 密码 ");
        fs::remove_dir_all(st.directory).unwrap();
    }
    #[test]
    fn provider_selection_and_validation() {
        let mut st = store();
        assert!(
            st.dispatch("save_provider", &[json!({"baseUrl":"file:///etc"})])
                .unwrap()
                .is_err()
        );
        let r=st.dispatch("save_provider",&[json!({"baseUrl":"https://example.com/","models":["a","a","b"],"apiKey":"secret123"})]).unwrap().unwrap();
        assert_eq!(st.model("").unwrap()["model"], "a");
        assert_eq!(st.model("").unwrap()["apiKey"], "secret123");
        let pid = s(&r["providerId"]);
        st.dispatch("set_provider_models", &[json!(pid), json!(["b"])])
            .unwrap()
            .unwrap();
        assert_eq!(st.model("").unwrap()["model"], "b");
        fs::remove_dir_all(st.directory).unwrap();
    }
    #[test]
    fn snippet_move_reset_preserves_custom() {
        let mut st = store();
        let a = st
            .dispatch("snippet_save_group", &[json!({"name":"A"})])
            .unwrap()
            .unwrap();
        let b = st
            .dispatch("snippet_save_group", &[json!({"name":"B"})])
            .unwrap()
            .unwrap();
        let x = st
            .dispatch(
                "snippet_save",
                &[json!({"groupId":a["groupId"],"command":"echo hi"})],
            )
            .unwrap()
            .unwrap();
        st.dispatch(
            "snippet_save",
            &[json!({"id":x["id"],"groupId":b["groupId"],"command":"echo bye"})],
        )
        .unwrap()
        .unwrap();
        assert_eq!(arr(&st.data["snippets"]["groups"][0]["items"]).len(), 0);
        assert_eq!(arr(&st.data["snippets"]["groups"][1]["items"]).len(), 1);
        st.dispatch("snippet_reset", &[]).unwrap().unwrap();
        assert_eq!(arr(&st.data["snippets"]["groups"]).len(), 2);
        fs::remove_dir_all(st.directory).unwrap();
    }
}
