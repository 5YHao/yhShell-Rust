use crate::{
    agent::{self, AgentService},
    app_password::AppPassword,
    history::{self, ConversationArchive},
    ssh::SessionManager,
    store::Store,
    transfer::default_download_dir,
    updater::Updater,
};
use serde_json::{Value, json};
use std::{
    collections::VecDeque,
    path::PathBuf,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
};
pub struct Backend {
    pub store: Arc<Mutex<Store>>,
    pub sessions: SessionManager,
    pub agent: AgentService,
    pub events: Arc<Mutex<VecDeque<Value>>>,
    pub updater: Mutex<Updater>,
    app_password: Mutex<AppPassword>,
    background_started: AtomicBool,
    archive: ConversationArchive,
    sync_lock: Mutex<()>,
    sync_attempts: Mutex<std::collections::HashMap<String, f64>>,
}
fn s(a: &[Value], i: usize) -> &str {
    a.get(i).and_then(Value::as_str).unwrap_or("")
}
impl Backend {
    pub fn new() -> Result<Arc<Self>, String> {
        let store = Store::new()?;
        let app_password = Mutex::new(AppPassword::new(&store.directory));
        let archive = ConversationArchive::new(&store.directory)?;
        let updater = Mutex::new(Updater::new(store.directory.clone()));
        let sessions = SessionManager::new(store.settings());
        let store = Arc::new(Mutex::new(store));
        let events = Arc::new(Mutex::new(VecDeque::new()));
        let agent = AgentService::new(store.clone(), sessions.clone(), events.clone());
        Ok(Arc::new(Self {
            store,
            sessions,
            events,
            agent,
            updater,
            app_password,
            background_started: AtomicBool::new(false),
            archive,
            sync_lock: Mutex::new(()),
            sync_attempts: Mutex::new(std::collections::HashMap::new()),
        }))
    }
    pub fn call(self: &Arc<Self>, method: &str, args: &[Value]) -> Value {
        match self.handle(method, args) {
            Ok(v) => v,
            Err(e) => json!({"ok":false,"error":e,"message":e}),
        }
    }
    fn handle(self: &Arc<Self>, m: &str, a: &[Value]) -> Result<Value, String> {
        {
            let mut auth = self.app_password.lock().unwrap();
            match m {
                "auth_status" => return Ok(json!({"ok":true,"status":auth.status()?})),
                "auth_setup" => {
                    auth.setup(s(a, 0), s(a, 1))?;
                    return Ok(json!({"ok":true}));
                }
                "auth_unlock" => {
                    auth.unlock(s(a, 0))?;
                    return Ok(json!({"ok":true}));
                }
                _ if !auth.is_unlocked() => return Err("请先解锁应用".into()),
                _ => {}
            }
        }
        match m {
            "bootstrap" => {
                let st = self.store.lock().unwrap();
                let mut v = st.public_state();
                v["ok"] = json!(true);
                v["snippets"] = st.snippets();
                drop(st);
                v["platform"] = json!("Windows");
                v["appVersion"] = json!(env!("CARGO_PKG_VERSION"));
                v["pythonVersion"] = json!("Rust native");
                v["webviewVersion"] = json!("Tauri 2 / WebView2");
                v["defaultDownloadDir"] = json!(default_download_dir());
                v["updateState"] = self.update_state();
                Ok(v)
            }
            "poll" => {
                let mut v = self.sessions.poll();
                v["ok"] = json!(true);
                v["events"] = json!(self.events.lock().unwrap().drain(..).collect::<Vec<_>>());
                v["time"] = json!(crate::updater::now());
                Ok(v)
            }
            "test_ssh_connection" => {
                let mut profile = a.first().filter(|p| p.is_object()).cloned().ok_or("连接参数无效")?;
                if ["host", "username"].iter().any(|&key| profile[key].as_str().unwrap_or("").trim().is_empty()) {
                    return Err("请填写主机地址和用户名".into());
                }
                if let Some(id) = profile["id"].as_str().filter(|id| !id.is_empty()).map(str::to_owned) {
                    self.store.lock().unwrap().fill_host_test_secret(&id, &mut profile)?;
                }
                let authenticated = self.sessions.test_connection(&profile)?;
                Ok(json!({"ok":authenticated,"requiresInteraction":!authenticated}))
            }
            "connect" => {
                let mut p = a.first().cloned().unwrap_or(json!({}));
                let id = p["hostId"].as_str().unwrap_or("").to_owned();
                if !id.is_empty() {
                    let mut st = self.store.lock().unwrap();
                    p["profile"] = st.host_profile(&id)?;
                    st.touch_host(&id)?;
                } else if p["save"] == true {
                    let profile = p["profile"].clone();
                    let mut st = self.store.lock().unwrap();
                    let r = st
                        .dispatch("save_host", &[profile])
                        .ok_or("保存主机失败")??;
                    p["profile"]["id"] = r["hostId"].clone();
                }
                let mut v = self.sessions.dispatch(m, &[p]).ok_or("连接接口未注册")??;
                v["hosts"] = self.store.lock().unwrap().public_state()["hosts"].clone();
                Ok(v)
            }
            "reconnect_session" => {
                let id = s(a, 0);
                let size = |i: usize, default| {
                    a.get(i).and_then(Value::as_u64).unwrap_or(default).clamp(1, 4096) as u32
                };
                let profile = self.sessions.session_profile(id).ok_or("会话不存在")?;
                self.sessions.reconnect(id, size(1, 120), size(2, 32), profile)
            }
            "close_session" => {
                let result = self.sessions.dispatch(m, a).ok_or("会话接口未注册")??;
                self.agent.forget(s(a, 0));
                Ok(result)
            }
            "save_settings" => {
                let v = self
                    .store
                    .lock()
                    .unwrap()
                    .dispatch(m, a)
                    .ok_or("设置接口未注册")??;
                self.sessions
                    .update_settings(self.store.lock().unwrap().settings());
                Ok(v)
            }
            "save_provider" => {
                let result = self.store.lock().unwrap().dispatch(m, a).ok_or("供应商接口未注册")??;
                if let Some(provider) = result["providers"].as_array().and_then(|providers| {
                    providers.iter().find(|p| p["id"] == result["providerId"])
                }) {
                    if empty_model_catalogue(provider)
                        && (provider["hasKey"] == true || provider["baseUrl"].as_str().is_some_and(|url| url.starts_with("http://")))
                    {
                        let weak = Arc::downgrade(self);
                        let id = provider["id"].as_str().unwrap_or_default().to_owned();
                        std::thread::spawn(move || {
                            if let Some(backend) = weak.upgrade() {
                                let _sync = backend.sync_lock.lock().unwrap();
                                if backend.sync_provider_catalogue(&id, true) == Ok(Some(true)) {
                                    backend.emit_models_changed();
                                }
                            }
                        });
                    }
                }
                Ok(result)
            }
            "fetch_provider_models" => {
                let p = a.first().cloned().unwrap_or(json!({}));
                let st = self.store.lock().unwrap();
                let provider = st.data["providers"]
                    .as_array()
                    .and_then(|list| list.iter().find(|v| v["id"] == p["providerId"]));
                let base = p["baseUrl"]
                    .as_str()
                    .filter(|s| !s.is_empty())
                    .or_else(|| provider.and_then(|v| v["baseUrl"].as_str()))
                    .unwrap_or("")
                    .to_owned();
                let key = p["apiKey"]
                    .as_str()
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned)
                    .unwrap_or_else(|| {
                        st.provider_key(p["providerId"].as_str().unwrap_or(""))
                            .unwrap_or_default()
                    });
                drop(st);
                Ok(agent::fetch_models(&base, &key))
            }
            "test_model" => {
                let model = self.store.lock().unwrap().model(s(a, 0))?;
                Ok(agent::test_model(&model))
            }
            "sync_all_models" => Ok(self.sync_models(true)),
            "conversation_list" => Ok(json!({"ok":true,"conversations":self.archive.list(300)})),
            "conversation_get" => {
                let r = self
                    .archive
                    .get(s(a, 0))
                    .ok_or("历史对话不存在或已被删除")?;
                let r = history::sanitize_record(&r);
                Ok(
                    json!({"ok":true,"conversation":history::record_summary(&r),"entries":history::record_entries(&r)}),
                )
            }
            "conversation_delete" => {
                self.agent.detach_record(s(a, 0));
                Ok(json!({"ok":true,"deleted":self.archive.delete(s(a,0))}))
            }
            "conversation_export" => {
                let r = self.archive.get(s(a, 0)).ok_or("历史对话不存在")?;
                let p = self.archive.directory.join(format!("{}.md", s(a, 0)));
                std::fs::write(&p, self.archive.to_markdown(&r)).map_err(|e| e.to_string())?;
                Ok(json!({"ok":true,"path":p}))
            }
            "update_status" => Ok(json!({"ok":true,"update":self.update_state()})),
            "check_updates" => {
                let v = self.updater.lock().unwrap().check(true);
                self.events
                    .lock()
                    .unwrap()
                    .push_back(json!({"type":"update_check","manual":true,"update":v}));
                Ok(json!({"ok":true,"started":true}))
            }
            "ignore_update" => {
                let latest = self.updater.lock().unwrap().state()["latestVersion"].clone();
                if latest.as_str() != Some(s(a, 0)) || latest.is_null() {
                    return Err("只能忽略当前已检测到的版本".into());
                }
                self.store
                    .lock()
                    .unwrap()
                    .dispatch("save_settings", &[json!({"updateIgnoredVersion":latest})])
                    .ok_or("设置接口未注册")?
            }
            "open_update_release" => {
                let v = self.updater.lock().unwrap().state();
                let url = v["release"]["url"].as_str().unwrap_or("");
                if !crate::updater::valid_release_url(url) {
                    return Err("没有可用的官方版本页面，请先检查更新".into());
                }
                open_path(url)?;
                Ok(json!({"ok":true}))
            }
            "open_config_dir" => {
                open_path(&self.store.lock().unwrap().directory.to_string_lossy())?;
                Ok(json!({"ok":true}))
            }
            "open_history_dir" => {
                open_path(&self.archive.directory.to_string_lossy())?;
                Ok(json!({"ok":true}))
            }
            "open_folder" => {
                let p = PathBuf::from(s(a, 0));
                if !p.is_dir() {
                    return Err("目录不存在".into());
                }
                open_path(&p.to_string_lossy())?;
                Ok(json!({"ok":true,"path":p}))
            }
            "open_hosts_file" => {
                let root = std::env::var("SystemRoot").unwrap_or("C:\\Windows".into());
                let path = PathBuf::from(root).join("System32/drivers/etc/hosts");
                if !path.is_file() {
                    return Err(format!("hosts 文件不存在：{}", path.display()));
                }
                std::process::Command::new("notepad.exe")
                    .arg(&path)
                    .spawn()
                    .map_err(|e| e.to_string())?;
                Ok(json!({"ok":true,"path":path}))
            }
            "pick_key_file" => Ok(
                json!({"ok":true,"path":rfd::FileDialog::new().pick_file().map(|p|p.to_string_lossy().into_owned()).unwrap_or_default()}),
            ),
            "zmodem_pick_files" => Ok(
                json!({"ok":true,"files":rfd::FileDialog::new().pick_files().unwrap_or_default().iter().map(|p|p.to_string_lossy().into_owned()).collect::<Vec<_>>()}),
            ),
            "zmodem_pick_directory" => Ok(
                json!({"ok":true,"path":rfd::FileDialog::new().set_directory(if s(a,0).is_empty(){default_download_dir()}else{PathBuf::from(s(a,0))}).pick_folder().map(|p|p.to_string_lossy().into_owned()).unwrap_or_default()}),
            ),
            _ => {
                if let Some(v) = self.agent.dispatch(m, a) {
                    return v;
                }
                if let Some(v) = self.sessions.dispatch(m, a) {
                    return v;
                }
                if let Some(v) = self.store.lock().unwrap().dispatch(m, a) {
                    return v;
                }
                Err(format!("未注册接口: {m}"))
            }
        }
    }
    fn update_state(&self) -> Value {
        let mut v = self.updater.lock().unwrap().state();
        v["ignored"] = json!(
            v["latestVersion"].is_string()
                && v["latestVersion"]
                    == self.store.lock().unwrap().settings()["updateIgnoredVersion"]
        );
        v
    }
    fn emit_models_changed(&self) {
        self.events.lock().unwrap().push_back(json!({"type":"models_changed"}));
    }
    fn sync_provider_catalogue(&self, id: &str, only_if_empty: bool) -> Result<Option<bool>, String> {
        let (provider, key) = {
            let store = self.store.lock().unwrap();
            let Some(provider) = saved_provider(&store, id) else { return Ok(None) };
            if only_if_empty && !empty_model_catalogue(provider) {
                return Ok(None);
            }
            (provider.clone(), store.provider_key(id)?)
        };
        let base = provider["baseUrl"].as_str().unwrap_or_default();
        if !base.starts_with("http://") && (!base.starts_with("https://") || key.is_empty()) {
            return Ok(None);
        }
        self.sync_attempts.lock().unwrap().insert(id.to_owned(), crate::updater::now());
        let response = agent::fetch_models(base, &key);
        if response["ok"] != true {
            return Err(response["message"].as_str().unwrap_or("获取模型失败").to_owned());
        }
        let mut store = self.store.lock().unwrap();
        if !saved_provider(&store, id).is_some_and(|p| {
            p["baseUrl"] == provider["baseUrl"] && p["apiKey"] == provider["apiKey"]
                && (!only_if_empty || empty_model_catalogue(p))
        }) {
            return Ok(None);
        }
        store.sync_provider_models(id, &response["models"], None).map(Some)
    }
    pub fn sync_models(&self, force: bool) -> Value {
        let _sync = self.sync_lock.lock().unwrap();
        let (providers, hours) = {
            let st = self.store.lock().unwrap();
            (
                st.data["providers"].as_array().cloned().unwrap_or_default(),
                st.settings()["modelSyncHours"].as_f64().unwrap_or(24.),
            )
        };
        let mut synced = 0;
        let mut changed = 0;
        let mut failed = vec![];
        for p in providers {
            let id = p["id"].as_str().unwrap_or("");
            let last_attempt = self
                .sync_attempts
                .lock()
                .unwrap()
                .get(id)
                .copied()
                .unwrap_or(0.);
            if !force
                && (hours <= 0.
                    || crate::updater::now()
                        - p["lastSync"].as_f64().unwrap_or(0.).max(last_attempt)
                        < hours * 3600.)
            {
                continue;
            }
            match self.sync_provider_catalogue(id, false) {
                Ok(Some(updated)) => {
                    synced += 1;
                    changed += usize::from(updated);
                }
                Ok(None) => {}
                Err(message) => failed.push(json!({"provider":p["name"],"message":message})),
            }
        }
        if changed > 0 {
            self.emit_models_changed();
        }
        let mut v = self.store.lock().unwrap().public_state();
        v["ok"] = json!(true);
        v["synced"] = json!(synced);
        v["changed"] = json!(changed);
        v["failed"] = json!(failed);
        v
    }
    pub fn start_background(self: &Arc<Self>) {
        if self.background_started.swap(true, Ordering::Relaxed) {
            return;
        }
        let weak = Arc::downgrade(self);
        std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_secs(5));
            while let Some(b) = weak.upgrade() {
                b.sync_models(false);
                if b.store.lock().unwrap().settings()["updateAutoCheck"] != false {
                    let v = b.updater.lock().unwrap().check(false);
                    if v["status"] == "available" {
                        b.events
                            .lock()
                            .unwrap()
                            .push_back(json!({"type":"update_check","manual":false,"update":v}));
                    }
                }
                drop(b);
                std::thread::sleep(std::time::Duration::from_secs(300));
            }
        });
    }
}
fn saved_provider<'a>(store: &'a Store, id: &str) -> Option<&'a Value> {
    store.data["providers"].as_array()?.iter().find(|p| p["id"] == id)
}
fn empty_model_catalogue(provider: &Value) -> bool {
    ["models", "modelOptions"].iter().all(|&key| provider[key].as_array().is_none_or(Vec::is_empty))
}
fn open_path(p: &str) -> Result<(), String> {
    std::process::Command::new("explorer.exe")
        .arg(p)
        .spawn()
        .map(|_| ())
        .map_err(|e| e.to_string())
}
