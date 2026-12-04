//! OpenAI-compatible streaming agent. Each chat owns its cancellation and worker state.
use crate::{
    history::{ConversationArchive, record_entries, sanitize_record},
    ssh::SessionManager,
    store::Store,
};
use regex::Regex;
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, HashMap, VecDeque},
    io::{BufRead, BufReader},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

fn s(v: &Value) -> &str {
    v.as_str().unwrap_or("")
}
fn uid() -> String {
    uuid::Uuid::new_v4().simple().to_string()
}
fn now() -> f64 {
    chrono::Utc::now().timestamp_millis() as f64 / 1000.0
}
fn matches(pattern: &str, text: &str) -> bool {
    Regex::new(pattern).is_ok_and(|r| r.is_match(text))
}
fn trunc(text: &str, n: usize) -> String {
    text.chars().take(n).collect()
}

pub fn chat_endpoint(base: &str) -> Result<String, String> {
    let b = base.trim().trim_end_matches('/');
    if b.is_empty() {
        return Err("未配置模型 Base URL".into());
    }
    Ok(if b.ends_with("/chat/completions") {
        b.into()
    } else if matches(r"/v\d+$", b) {
        format!("{b}/chat/completions")
    } else {
        format!("{b}/v1/chat/completions")
    })
}
pub fn models_endpoint_candidates(base: &str) -> Result<Vec<String>, String> {
    let b = base.trim().trim_end_matches('/');
    if b.is_empty() {
        return Err("未配置模型 Base URL".into());
    }
    let b = b.strip_suffix("/chat/completions").unwrap_or(b);
    Ok(if b.ends_with("/models") {
        vec![b.into()]
    } else if matches(r"/v\d+$", b) {
        vec![format!("{b}/models")]
    } else {
        vec![format!("{b}/v1/models"), format!("{b}/models")]
    })
}
pub fn parse_models(payload: &Value) -> Vec<String> {
    let items = payload.as_array().or_else(|| {
        ["data", "models", "result", "items"]
            .iter()
            .find_map(|k| payload[*k].as_array())
    });
    let mut out = vec![];
    if let Some(items) = items {
        for item in items.iter().take(1000) {
            let name = if item.is_string() {
                s(item)
            } else {
                ["id", "name", "model"]
                    .iter()
                    .map(|k| s(&item[*k]))
                    .find(|n| !n.is_empty())
                    .unwrap_or("")
            };
            let name = trunc(name.trim(), 160);
            if !name.is_empty() && !out.contains(&name) {
                out.push(name)
            }
        }
    }
    out
}
fn client(timeout: f64) -> Result<reqwest::blocking::Client, String> {
    reqwest::blocking::Client::builder()
        .connect_timeout(Duration::from_secs(15))
        .timeout(Duration::from_secs_f64(timeout.clamp(1.0, 3600.0)))
        .user_agent("yhShell/0.1")
        .build()
        .map_err(|e| e.to_string())
}
fn auth(req: reqwest::blocking::RequestBuilder, key: &str) -> reqwest::blocking::RequestBuilder {
    if key.is_empty() {
        req
    } else {
        req.bearer_auth(key)
    }
}
fn response_error(response: reqwest::blocking::Response) -> String {
    let code = response.status();
    let text = response.text().unwrap_or_default();
    if let Ok(v) = serde_json::from_str::<Value>(&text) {
        for v in [&v["error"]["message"], &v["error"], &v["message"]] {
            if let Some(t) = v.as_str() {
                return format!("HTTP {code}：{}", trunc(t, 600));
            }
        }
    }
    format!("HTTP {code}：{}", trunc(text.trim(), 600))
}
pub fn fetch_models(base: &str, key: &str) -> Value {
    let run = || -> Result<Value, String> {
        let endpoints = models_endpoint_candidates(base)?;
        let client = client(20.0)?;
        for (i, url) in endpoints.iter().enumerate() {
            let r = auth(client.get(url), key)
                .header("Accept", "application/json")
                .send()
                .map_err(|e| format!("请求失败：{e}"))?;
            if r.status().as_u16() == 404 && i + 1 < endpoints.len() {
                continue;
            }
            if !r.status().is_success() {
                return Err(response_error(r));
            }
            let v: Value = r
                .json()
                .map_err(|_| "上游返回的不是 JSON，可能不是 OpenAI 兼容接口")?;
            let models = parse_models(&v);
            if models.is_empty() {
                return Err("接口请求成功，但返回中没有模型列表".into());
            }
            return Ok(
                json!({"ok":true,"models":models,"endpoint":url,"message":format!("获取到 {} 个模型",models.len())}),
            );
        }
        Err("无法获取模型列表".into())
    };
    run().unwrap_or_else(|e| json!({"ok":false,"message":e}))
}
pub fn test_model(model: &Value) -> Value {
    let run = || -> Result<Value, String> {
        let start = Instant::now();
        let r=auth(client(40.0)?.post(chat_endpoint(s(&model["baseUrl"]))?),s(&model["apiKey"])).json(&json!({"model":model["model"],"messages":[{"role":"user","content":"ping"}],"max_tokens":8,"stream":false})).send().map_err(|e|format!("请求失败：{e}"))?;
        if !r.status().is_success() {
            return Err(response_error(r));
        }
        let elapsed = start.elapsed().as_millis() as u64;
        let data: Value = r.json().unwrap_or(Value::Null);
        let reply = trunc(s(&data["choices"][0]["message"]["content"]), 60);
        Ok(
            json!({"ok":true,"latency":elapsed,"message":format!("连接成功（{elapsed} ms）{}",if reply.is_empty(){String::new()}else{format!("：{reply}")})}),
        )
    };
    run().unwrap_or_else(|e| json!({"ok":false,"message":e}))
}

const SAFE: &str = "ls,ll,la,cat,head,tail,grep,egrep,fgrep,rg,find,df,du,free,ps,uptime,whoami,id,hostname,uname,pwd,date,stat,wc,file,lsblk,echo,which,type,printenv,lscpu,nproc,vmstat,iostat,systemctl status,systemctl is-active,systemctl is-enabled,journalctl,docker ps,docker images,docker logs,docker inspect,git status,git log,git diff,git show,git branch,git remote,netstat,ss,ip addr,ip route,ip link,ping,curl -I,curl -s,dig,nslookup,getent,top -b,sensors,openssl x509,md5sum,sha256sum,awk,sed -n,sort,uniq,cut,tr,jq,yq,tree,locate,env";
pub fn split_stages(command: &str) -> Vec<(String, String)> {
    let c: Vec<char> = command.chars().collect();
    let (mut out, mut part, mut op) = (vec![], String::new(), String::new());
    let (mut quote, mut escaped, mut i) = ('\0', false, 0);
    while i < c.len() {
        let ch = c[i];
        if escaped {
            part.push(ch);
            escaped = false;
        } else if ch == '\\' && quote != '\'' {
            part.push(ch);
            escaped = true;
        } else if quote != '\0' {
            part.push(ch);
            if ch == quote {
                quote = '\0'
            }
        } else if ch == '\'' || ch == '"' {
            quote = ch;
            part.push(ch)
        } else if ch == '|' || ch == ';' || (ch == '&' && c.get(i + 1) == Some(&'&')) {
            out.push((op, std::mem::take(&mut part)));
            op = ch.to_string();
            if c.get(i + 1) == Some(&ch) && ch != ';' {
                op.push(ch);
                i += 1;
            }
        } else {
            part.push(ch)
        }
        i += 1;
    }
    out.push((op, part));
    out
}
fn stage_safety(text: &str) -> Result<(), String> {
    let t = text.trim();
    let head = t.split_whitespace().next().unwrap_or("");
    if t.is_empty() {
        return Err("命令为空".into());
    }
    if head == "env" && t.split_whitespace().count() > 1 {
        return Err("`env` 可启动其他程序".into());
    }
    for (h, p, r) in [
        (
            "find",
            r"\s-(exec|execdir|ok|okdir|delete|fprint\w*|fprintf)\b",
            "find 参数可执行程序或写文件",
        ),
        ("awk", r"(?i)\bsystem\s*\(|[|>]", "awk 可执行程序或写文件"),
        (
            "sort",
            r"--compress-program|--output|\s-[^-\s]*o",
            "sort 参数可执行程序或写文件",
        ),
    ] {
        if head == h && matches(p, t) {
            return Err(r.into());
        }
    }
    // Guard read-looking tools with write/execute flags omitted by the Python whitelist.
    if head == "git" {
        let words: Vec<_> = t.split_whitespace().collect();
        if words.get(1) == Some(&"branch")
            && words.iter().skip(2).any(|w| {
                ![
                    "-a",
                    "-r",
                    "--all",
                    "--remotes",
                    "--list",
                    "-v",
                    "-vv",
                    "--show-current",
                    "--no-color",
                ]
                .contains(w)
            })
        {
            return Err("git branch 参数可能修改分支".into());
        }
        if words.get(1) == Some(&"remote")
            && words
                .iter()
                .skip(2)
                .any(|w| !["-v", "--verbose"].contains(w))
        {
            return Err("git remote 参数可能修改配置".into());
        }
    }
    if head == "curl"
        && t.split_whitespace()
            .filter(|w| w.starts_with('-'))
            .any(|w| {
                ![
                    "-I",
                    "-s",
                    "-S",
                    "-sS",
                    "-L",
                    "-IL",
                    "--head",
                    "--silent",
                    "--show-error",
                    "--location",
                    "--max-time",
                    "--connect-timeout",
                ]
                .contains(&w)
            })
    {
        return Err("curl 参数可能上传、写入或更改请求".into());
    }
    if (head == "rg" && matches(r"--pre(?:=|\s|$)|--hostname-bin", t))
        || (head == "find" && matches(r"\s-fls\b", t))
        || (head == "sed" && matches(r"\b[ewr]\s|\s(--in-place|-i)\b", t))
    {
        return Err("参数可能启动程序或写入文件".into());
    }
    if (head == "git"
        && matches(
            r"\s(-c|--exec-path|--git-dir|--work-tree)\b|\s(--output|--ext-diff|--textconv|--no-index|-[dDmM])\b",
            t,
        ))
        || (head == "curl"
            && matches(
                r"\s(-[oOTKXduF]|--output|--upload-file|--config|--request|--data|--form|--next)\b",
                t,
            ))
        || (head == "jq" && t.contains("--run-tests"))
    {
        return Err("参数可能修改状态或执行程序".into());
    }
    if head == "sed" && !matches(r#"^sed\s+-n\s+['\"]?[0-9,$ /.-]*p['\"]?(?:\s+[^-].*)?$"#, t) {
        return Err("sed 脚本需要确认".into());
    }
    if head == "awk" && matches(r"\bgetline\b|\bclose\s*\(", t) {
        return Err("awk 脚本需要确认".into());
    }
    if (head == "date" && matches(r"\s(-s|--set)(\s|=|$)", t))
        || (head == "hostname"
            && t.split_whitespace().skip(1).any(|w| {
                ![
                    "-a",
                    "-A",
                    "-b",
                    "-d",
                    "-f",
                    "-i",
                    "-I",
                    "-s",
                    "--fqdn",
                    "--all-ip-addresses",
                ]
                .contains(&w)
            }))
        || (head == "ip" && matches(r"\b(add|del|delete|set|flush|replace|change|append)\b", t))
    {
        return Err("参数可能修改系统状态".into());
    }
    let chars: Vec<char> = t.chars().collect();
    let (mut q, mut i) = ('\0', 0);
    while i < chars.len() {
        let c = chars[i];
        if c == '\r' || c == '\n' {
            return Err("含换行".into());
        }
        if q == '\'' {
            if c == '\'' {
                q = '\0'
            }
        } else if c == '\\' {
            i += 1;
            if i >= chars.len() {
                return Err("转义不完整".into());
            }
            let n = chars[i];
            if n == '\r' || n == '\n' || (q == '\0' && !";|&<> ".contains(n)) {
                return Err("含需确认的转义语法".into());
            }
        } else if c == '`' || c == '$' {
            return Err("含命令替换或变量展开".into());
        } else if q != '\0' {
            if c == q {
                q = '\0'
            }
        } else if c == '\'' || c == '"' {
            q = c
        } else if ";|&<>(){}#".contains(c) {
            return Err("含复杂 shell 语法或重定向".into());
        }
        i += 1;
    }
    if q != '\0' {
        return Err("引号未闭合".into());
    }
    // Shell command names are case sensitive; do not whitelist uppercase executables.
    if !SAFE
        .split(',')
        .any(|p| t == p || t.starts_with(&format!("{p} ")))
    {
        return Err(format!("`{head}` 不在只读白名单"));
    }
    Ok(())
}
pub fn command_safety(command: &str) -> (bool, String) {
    for (i, (op, part)) in split_stages(command.trim()).iter().enumerate() {
        if let Err(e) = stage_safety(part) {
            return (
                false,
                if i == 0 {
                    e
                } else {
                    format!("`{op}` 第 {} 段：{e}", i + 1)
                },
            );
        }
    }
    (true, String::new())
}
pub fn is_safe_command(command: &str) -> bool {
    command_safety(command).0
}
pub fn is_dangerous_command(command: &str) -> bool {
    [r"(?i)\brm\b[^\n]*\s/(\s|$|\*|etc\b|usr\b|var\b|boot\b|home\b|root\b|bin\b|sbin\b|lib\b|opt\b|srv\b|sys\b|proc\b|dev\b)",r"(?i)\bmkfs(\.\w+)?\b",r"(?i)\bdd\b[^\n]*\bof=",r"(?i)\b(shutdown|reboot|poweroff|halt|userdel|groupdel)\b",r"(?i)\binit\s+[06]\b",r":\(\)\s*\{",r"(?i)\bchmod\s+-R\s+777\s+/",r">\s*/dev/(sd|nvme|hd)",r"(?i)\b(curl|wget)\b[^\n]*\|\s*(ba)?sh",r"(?i)\b(iptables|nft|ufw|firewall-cmd)\b",r"(?i)(/etc/ssh/|sshd_config)",r"(?i)\b(truncate|wipefs|shred)\b"].iter().any(|p|matches(p,command))
}
pub fn parse_tool_arguments(raw: &str) -> (String, String) {
    match serde_json::from_str::<Value>(raw) {
        Ok(v) if v.is_object() => (
            s(&v["command"]).trim().into(),
            s(&v["explanation"]).trim().into(),
        ),
        Ok(v) => (
            if v.is_string() {
                s(&v).into()
            } else {
                v.to_string()
            },
            String::new(),
        ),
        Err(_) => (raw.trim().into(), String::new()),
    }
}
fn tools() -> Value {
    json!([{"type":"function","function":{"name":"run_command","description":"在当前 SSH 终端执行命令，输出与退出码返回模型。危险命令始终需要用户确认。","parameters":{"type":"object","properties":{"command":{"type":"string","description":"完整 shell 命令"},"explanation":{"type":"string","description":"简短说明目的与风险"}},"required":["command","explanation"]}}}])
}

#[derive(Default)]
struct State {
    messages: Vec<Value>,
    meta: serde_json::Map<String, Value>,
    pending: Vec<String>,
    decisions: VecDeque<(String, String)>,
    running: bool,
    executing: bool,
    busy: bool,
    model: Value,
    settings: Value,
    steps: u64,
    record: String,
    created: f64,
    identity: Value,
    env: String,
    persist_warned: bool,
}
struct Conversation {
    state: Mutex<State>,
    cancel: AtomicBool,
}
impl Conversation {
    fn new() -> Self {
        Self {
            state: Mutex::new(State::default()),
            cancel: AtomicBool::new(false),
        }
    }
}
struct Inner {
    store: Arc<Mutex<Store>>,
    sessions: SessionManager,
    events: Arc<Mutex<VecDeque<Value>>>,
    chats: Mutex<HashMap<String, (String, Arc<Conversation>)>>,
    archive: Option<ConversationArchive>,
}
#[derive(Clone)]
pub struct AgentService {
    inner: Arc<Inner>,
}
impl AgentService {
    pub fn new(
        store: Arc<Mutex<Store>>,
        sessions: SessionManager,
        events: Arc<Mutex<VecDeque<Value>>>,
    ) -> Self {
        let archive = store
            .lock()
            .ok()
            .and_then(|s| ConversationArchive::new(&s.directory).ok());
        Self {
            inner: Arc::new(Inner {
                store,
                sessions,
                events,
                chats: Mutex::new(HashMap::new()),
                archive,
            }),
        }
    }
    fn conv(&self, id: &str) -> (String, Arc<Conversation>) {
        self.inner
            .chats
            .lock()
            .unwrap()
            .entry(id.into())
            .or_insert_with(|| (id.into(), Arc::new(Conversation::new())))
            .clone()
    }
    fn emit(&self, id: &str, ssh: &str, mut event: Value) {
        event["session"] = json!(id);
        event["sshSession"] = json!(ssh);
        if let Ok(mut q) = self.inner.events.lock() {
            q.push_back(event)
        }
    }
    fn busy(&self, id: &str, ssh: &str, c: &Conversation, b: bool) {
        c.state.lock().unwrap().busy = b;
        self.emit(id, ssh, json!({"type":"busy","busy":b}));
    }
    fn record(st: &State) -> Value {
        let title = st
            .messages
            .iter()
            .find(|m| m["role"] == "user")
            .map(|m| trunc(s(&m["content"]).lines().next().unwrap_or(""), 60))
            .unwrap_or_else(|| "未命名对话".into());
        json!({"version":1,"id":st.record,"title":title,"host":st.identity["host"],"port":st.identity["port"],"username":st.identity["username"],"hostName":st.identity["name"],"model":st.model["model"],"createdAt":st.created,"updatedAt":now(),"messages":st.messages,"toolMeta":st.meta})
    }
    fn persist(&self, id: &str, ssh: &str, c: &Conversation) {
        let mut st = c.state.lock().unwrap();
        if st.record.is_empty() {
            return;
        }
        if let Some(a) = &self.inner.archive {
            if let Err(e) = a.save(&Self::record(&st)) {
                if !st.persist_warned {
                    st.persist_warned = true;
                    self.emit(
                        id,
                        ssh,
                        json!({"type":"notice","message":format!("本地对话保存失败：{e}")}),
                    );
                }
            }
        }
    }
    fn history(c: &Conversation) -> Value {
        let st = c.state.lock().unwrap();
        let mut entries = record_entries(&Self::record(&st))
            .as_array()
            .cloned()
            .unwrap_or_default();
        for id in &st.pending {
            let mut e = st.meta[id].clone();
            e["role"] = json!("tool");
            e["callId"] = json!(id);
            e["status"] = json!("pending");
            entries.push(e)
        }
        json!(entries)
    }
    pub fn forget(&self, ssh: &str) {
        let mut chats = self.inner.chats.lock().unwrap();
        chats.retain(|id, (sid, c)| {
            let keep = id != ssh && sid != ssh;
            if !keep {
                c.cancel.store(true, Ordering::SeqCst);
            }
            keep
        });
    }
    pub fn detach_record(&self, record: &str) {
        for (_, c) in self.inner.chats.lock().unwrap().values() {
            let mut st = c.state.lock().unwrap();
            if st.record == record {
                st.record.clear();
                st.created = 0.0;
            }
        }
    }
    pub fn dispatch(&self, method: &str, args: &[Value]) -> Option<Result<Value, String>> {
        let a = |i: usize| args.get(i).map(s).unwrap_or("");
        let id = a(0);
        let result = match method {
            "agent_create" => {
                if self.inner.sessions.session_profile(id).is_none() {
                    json!({"ok":false,"error":"请先连接服务器"})
                } else {
                    let chat = uid();
                    self.inner
                        .chats
                        .lock()
                        .unwrap()
                        .insert(chat.clone(), (id.into(), Arc::new(Conversation::new())));
                    json!({"ok":true,"chatId":chat})
                }
            }
            "agent_send" => self.send(id, a(1)),
            "agent_history" => {
                let (_, c) = self.conv(id);
                let messages = Self::history(&c);
                let busy = c.state.lock().unwrap().busy;
                json!({"ok":true,"messages":messages,"busy":busy})
            }
            "agent_cancel" => {
                let (ssh, c) = self.conv(id);
                c.cancel.store(true, Ordering::SeqCst);
                let pending = {
                    let mut st = c.state.lock().unwrap();
                    if st.executing {
                        let _ = self.inner.sessions.interrupt(&ssh);
                    }
                    let mut pending = std::mem::take(&mut st.pending);
                    pending.extend(st.decisions.drain(..).map(|(call, _)| call));
                    pending
                };
                for call in pending {
                    self.skip(id, &ssh, &c, &call);
                }
                self.busy(id, &ssh, &c, false);
                self.emit(id, &ssh, json!({"type":"cancelled"}));
                json!({"ok":true})
            }
            "agent_clear" => {
                let (ssh, c) = self.conv(id);
                let mut st = c.state.lock().unwrap();
                if st.running {
                    json!({"ok":false,"error":"AI 正在回复中，请先取消并等待结束"})
                } else {
                    c.cancel.store(true, Ordering::SeqCst);
                    *st = State::default();
                    drop(st);
                    self.emit(id, &ssh, json!({"type":"busy","busy":false}));
                    json!({"ok":true})
                }
            }
            "agent_resolve" => self.resolve(id, a(1), a(2), a(3)),
            "agent_load" => self.load(id, a(1)),
            _ => return None,
        };
        Some(Ok(result))
    }
    fn send(&self, id: &str, text: &str) -> Value {
        let text = text.trim();
        if text.is_empty() {
            return json!({"ok":false,"error":"消息为空"});
        }
        let (ssh, c) = self.conv(id);
        let Some(profile) = self.inner.sessions.session_profile(&ssh) else {
            return json!({"ok":false,"error":"会话不存在，请先连接服务器"});
        };
        {
            let mut st = c.state.lock().unwrap();
            if st.running {
                return json!({"ok":false,"error":"AI 正在回复中，请稍候"});
            }
            if !st.pending.is_empty() {
                return json!({"ok":false,"error":"还有待确认的命令，请先处理"});
            }
            let store = self.inner.store.lock().unwrap();
            st.model = match store.model("") {
                Ok(m) => m,
                Err(e) => return json!({"ok":false,"error":e}),
            };
            st.settings = store.settings();
            st.steps = 0;
            st.identity = profile;
            if st.record.is_empty() {
                st.record = uid()[..16].into();
                st.created = now();
            }
            st.messages.push(json!({"role":"user","content":text}));
            st.running = true;
            st.busy = true;
            c.cancel.store(false, Ordering::SeqCst);
        }
        self.persist(id, &ssh, &c);
        self.emit(id, &ssh, json!({"type":"busy","busy":true}));
        self.spawn(id.into(), ssh, c);
        json!({"ok":true})
    }
    fn resolve(&self, id: &str, call: &str, action: &str, command: &str) -> Value {
        if action != "run" && action != "skip" {
            return json!({"ok":false,"error":"无效操作"});
        }
        let (ssh, c) = self.conv(id);
        let start;
        {
            let mut st = c.state.lock().unwrap();
            let Some(pos) = st.pending.iter().position(|p| p == call) else {
                return json!({"ok":false,"error":"该命令已处理或不存在"});
            };
            st.pending.remove(pos);
            if action == "run" && !command.trim().is_empty() {
                st.meta.get_mut(call).unwrap()["command"] = json!(command.trim());
            }
            st.decisions.push_back((call.into(), action.into()));
            start = !st.running;
            if start {
                st.running = true;
            }
        }
        if start {
            self.spawn(id.into(), ssh, c);
        }
        json!({"ok":true})
    }
    fn load(&self, id: &str, record: &str) -> Value {
        let Some(a) = &self.inner.archive else {
            return json!({"ok":false,"error":"本地对话存储不可用"});
        };
        let (ssh, c) = self.conv(id);
        let Some(p) = self.inner.sessions.session_profile(&ssh) else {
            return json!({"ok":false,"error":"请先连接服务器再继续历史对话"});
        };
        let Some(r) = a.get(record) else {
            return json!({"ok":false,"error":"历史对话不存在或已被删除"});
        };
        for key in ["host", "port", "username"] {
            if r[key] != p[key] {
                return json!({"ok":false,"error":"该对话属于另一台主机，请先连接对应服务器"});
            }
        }
        {
            let mut st = c.state.lock().unwrap();
            if st.running || !st.pending.is_empty() {
                return json!({"ok":false,"error":"AI 正在回复或有待确认命令，请稍候"});
            }
            let r = sanitize_record(&r);
            st.messages = r["messages"].as_array().cloned().unwrap_or_default();
            st.meta = r["toolMeta"].as_object().cloned().unwrap_or_default();
            st.record = record.into();
            st.created = r["createdAt"].as_f64().unwrap_or_else(now);
            st.identity = p;
            st.env.clear();
            st.steps = 0;
            st.decisions.clear();
            st.persist_warned = false;
        }
        json!({"ok":true,"entries":Self::history(&c)})
    }
    fn spawn(&self, id: String, ssh: String, c: Arc<Conversation>) {
        let this = self.clone();
        std::thread::spawn(move || {
            let result =
                std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| this.run(&id, &ssh, &c)));
            if result.is_err() {
                if let Ok(mut st) = c.state.lock() {
                    st.running = false;
                    st.busy = false;
                }
                this.emit(
                    &id,
                    &ssh,
                    json!({"type":"error","message":"AI 工作线程异常退出"}),
                );
                this.emit(&id, &ssh, json!({"type":"busy","busy":false}));
            }
        });
    }
    fn skip(&self, id: &str, ssh: &str, c: &Conversation, call: &str) {
        let mut st = c.state.lock().unwrap();
        if let Some(meta) = st.meta.get_mut(call) {
            meta["status"] = json!("skipped");
            meta["output"] = json!("用户跳过了这条命令。");
        }
        st.messages.push(
            json!({"role":"tool","tool_call_id":call,"content":"用户跳过了这条命令，未执行。"}),
        );
        drop(st);
        self.emit(id,ssh,json!({"type":"tool_update","callId":call,"status":"skipped","output":"","exitCode":null}));
        self.persist(id, ssh, c);
    }
    fn execute(&self, id: &str, ssh: &str, c: &Conversation, call: &str) {
        if c.cancel.load(Ordering::SeqCst) {
            self.skip(id, ssh, c, call);
            return;
        }
        let (command, timeout, mut card) = {
            let mut st = c.state.lock().unwrap();
            let timeout = st.settings["commandTimeout"]
                .as_f64()
                .unwrap_or(90.0)
                .clamp(1.0, 3600.0);
            let meta = st.meta.get_mut(call).unwrap();
            let command = s(&meta["command"]).trim().to_owned();
            let (safe, reason) = command_safety(&command);
            meta["safe"] = json!(safe);
            meta["safeReason"] = json!(reason);
            meta["dangerous"] = json!(is_dangerous_command(&command));
            meta["status"] = json!("running");
            let card = meta.clone();
            st.executing = true;
            (command, timeout, card)
        };
        card["callId"] = json!(call);
        card["auto"] = json!(true);
        self.emit(id, ssh, json!({"type":"tool","call":card}));
        self.emit(id,ssh,json!({"type":"tool_update","callId":call,"status":"running","output":"","exitCode":null}));
        if c.cancel.load(Ordering::SeqCst) {
            c.state.lock().unwrap().executing = false;
            self.skip(id, ssh, c, call);
            return;
        }
        let result = if command.is_empty() {
            Err("命令为空".into())
        } else {
            self.inner.sessions.execute(ssh, &command, timeout)
        };
        let (status, output, exit) = match result {
            Ok(r) => {
                let status = if r["timedOut"] == true {
                    "timeout"
                } else if r["exitCode"] == 0 {
                    "done"
                } else {
                    "error"
                };
                (status, s(&r["output"]).to_owned(), r["exitCode"].clone())
            }
            Err(e) => ("error", format!("执行失败：{e}"), Value::Null),
        };
        {
            let mut st = c.state.lock().unwrap();
            st.executing = false;
            let meta = st.meta.get_mut(call).unwrap();
            meta["status"] = json!(status);
            meta["output"] = json!(output);
            meta["exitCode"] = exit.clone();
            let summary = trunc(
                &format!("$ {command}\n退出码：{exit}\n输出：\n{output}"),
                24000,
            );
            st.messages
                .push(json!({"role":"tool","tool_call_id":call,"content":summary}));
        }
        self.emit(id,ssh,json!({"type":"tool_update","callId":call,"status":status,"output":output,"exitCode":exit}));
        self.persist(id, ssh, c);
    }
    fn run(&self, id: &str, ssh: &str, c: &Conversation) {
        self.busy(id, ssh, c, true);
        let outcome = (|| -> Result<(), String> {
            if self.inner.sessions.session_profile(ssh).is_none() {
                return Err("会话已关闭".into());
            }
            let probe = c.state.lock().unwrap().env.is_empty();
            if probe && !c.cancel.load(Ordering::SeqCst) {
                let env = match self.inner.sessions.execute(
                    ssh,
                    "uname -srm 2>/dev/null; whoami; pwd",
                    10.0,
                ) {
                    Ok(r) => s(&r["output"]).trim().replace('\n', " / "),
                    Err(e) => {
                        self.emit(
                            id,
                            ssh,
                            json!({"type":"error","message":format!("无法在终端里执行命令：{e}")}),
                        );
                        String::new()
                    }
                };
                c.state.lock().unwrap().env = if env.is_empty() { "未知".into() } else { env };
            }
            loop {
                if c.cancel.load(Ordering::SeqCst) {
                    return Ok(());
                }
                let decision = c.state.lock().unwrap().decisions.pop_front();
                if let Some((call, action)) = decision {
                    if action == "skip" {
                        self.skip(id, ssh, c, &call)
                    } else {
                        self.execute(id, ssh, c, &call)
                    }
                    continue;
                }
                let (model, messages, timeout) = {
                    let mut st = c.state.lock().unwrap();
                    if !st.pending.is_empty() {
                        return Ok(());
                    }
                    let max = st.settings["maxAgentSteps"]
                        .as_u64()
                        .unwrap_or(8)
                        .clamp(1, 100);
                    if st.steps >= max {
                        self.emit(id,ssh,json!({"type":"notice","message":format!("已达到单轮 {max} 步自动执行上限，先停在这里。可以继续回复「继续」让我接着做。")}));
                        return Ok(());
                    }
                    st.steps += 1;
                    let p = &st.identity;
                    let prompt = format!(
                        "你是 yhShell 桌面 SSH 客户端内置 AI 运维助手。使用简体中文（用户使用其他语言时跟随用户），结论优先、简洁专业。\n当前主机：{}@{}:{}；环境：{}；工作目录：远端 shell 当前目录。\n需要读取或修改远端服务器时必须调用 run_command，不得臆造输出。命令直接输入用户可见终端，禁止全屏交互程序或需要密码输入的命令。执行结果后继续推理直到给出结论。优先只读收集信息；修改操作先说明目的和风险。危险操作（删除关键路径、格式化、写磁盘、修改防火墙/SSH、重启/关机、清空数据）必须用户明确要求并确认风险。输出截断时缩小范围；失败时先分析，不盲目重复。",
                        s(&p["username"]),
                        s(&p["host"]),
                        p["port"],
                        if st.env.is_empty() { "未知" } else { &st.env }
                    );
                    let mut messages = vec![json!({"role":"system","content":prompt})];
                    let mut cut = st.messages.len().saturating_sub(40);
                    while cut < st.messages.len() && st.messages[cut]["role"] == "tool" {
                        cut += 1
                    }
                    for m in &st.messages[cut..] {
                        let mut m = m.clone();
                        if m["role"] == "tool" {
                            m["content"] = json!(trunc(s(&m["content"]), 24000));
                        }
                        messages.push(m)
                    }
                    (
                        st.model.clone(),
                        messages,
                        st.settings["commandTimeout"].as_f64().unwrap_or(90.0) + 90.0,
                    )
                };
                let result = stream_chat(&model, &messages, timeout, &c.cancel, |text| {
                    self.emit(id, ssh, json!({"type":"delta","text":text}))
                })?;
                if c.cancel.load(Ordering::SeqCst) {
                    return Ok(());
                }
                let calls = result["tool_calls"].as_array().cloned().unwrap_or_default();
                {
                    let mut st = c.state.lock().unwrap();
                    let mut assistant = json!({"role":"assistant","content":result["content"]});
                    if !calls.is_empty() {
                        assistant["tool_calls"] = json!(calls)
                    }
                    st.messages.push(assistant);
                }
                self.persist(id, ssh, c);
                if calls.is_empty() {
                    if s(&result["content"]).trim().is_empty() {
                        self.emit(id,ssh,json!({"type":"notice","message":"模型返回了空回复。可以换个说法，或检查当前模型的接口配置。"}));
                    }
                    return Ok(());
                }
                let mut auto = vec![];
                for call in calls {
                    let cid = s(&call["id"]);
                    if call["function"]["name"] != "run_command" {
                        let message = format!(
                            "错误：不支持的工具 {}，只能调用 run_command。",
                            s(&call["function"]["name"])
                        );
                        c.state
                            .lock()
                            .unwrap()
                            .messages
                            .push(json!({"role":"tool","tool_call_id":cid,"content":message}));
                        self.emit(id,ssh,json!({"type":"tool_update","callId":cid,"status":"error","output":message,"exitCode":null}));
                        continue;
                    }
                    let (mut command, explanation) =
                        parse_tool_arguments(s(&call["function"]["arguments"]));
                    if command.starts_with("```") {
                        command = command.trim_matches('`').trim().into();
                        if ["sh", "shell", "bash"].contains(&command.lines().next().unwrap_or("")) {
                            command = command
                                .split_once('\n')
                                .map(|(_, c)| c.trim().to_owned())
                                .unwrap_or_default();
                        }
                    }
                    let (safe, reason) = command_safety(&command);
                    let dangerous = is_dangerous_command(&command);
                    let mut st = c.state.lock().unwrap();
                    let approval = st.settings["agentApproval"]
                        .as_str()
                        .unwrap_or("confirm")
                        .to_owned();
                    let meta = json!({"command":command,"explanation":explanation,"safe":safe,"safeReason":reason,"dangerous":dangerous,"approval":approval,"status":"pending","output":"","exitCode":null});
                    st.meta.insert(cid.into(), meta.clone());
                    if !dangerous && (approval == "auto" || (approval == "safe" && safe)) {
                        auto.push(cid.to_owned());
                    } else {
                        st.pending.push(cid.into());
                        let mut card = meta;
                        card["callId"] = json!(cid);
                        self.emit(id, ssh, json!({"type":"tool","call":card}));
                    }
                }
                self.persist(id, ssh, c);
                for call in auto {
                    self.execute(id, ssh, c, &call);
                }
            }
        })();
        if let Err(e) = outcome {
            if !c.cancel.load(Ordering::SeqCst) {
                self.emit(id, ssh, json!({"type":"error","message":e}));
            }
        }
        if c.cancel.load(Ordering::SeqCst) {
            let remaining = {
                let mut st = c.state.lock().unwrap();
                let mut ids = std::mem::take(&mut st.pending);
                ids.extend(st.decisions.drain(..).map(|(call, _)| call));
                ids
            };
            for call in remaining {
                self.skip(id, ssh, c, &call);
            }
        }
        // Resolve may race with a network completion: transfer ownership under the same state lock.
        let restart = {
            let mut st = c.state.lock().unwrap();
            st.busy = false;
            let restart = !st.decisions.is_empty() && !c.cancel.load(Ordering::SeqCst);
            st.running = restart;
            self.emit(id, ssh, json!({"type":"busy","busy":false}));
            restart
        };
        if restart {
            let (_, live) = self.conv(id);
            self.spawn(id.into(), ssh.into(), live);
        }
    }
}

fn stream_chat<F: FnMut(&str)>(
    model: &Value,
    messages: &[Value],
    timeout: f64,
    cancel: &AtomicBool,
    mut on_delta: F,
) -> Result<Value, String> {
    let key = s(&model["apiKey"]);
    let base = s(&model["baseUrl"]);
    if key.is_empty() && base.to_lowercase().starts_with("https://") {
        return Err("当前模型没有配置 API Key，请到「设置 → AI 模型」填写".into());
    }
    let payload = json!({"model":model["model"],"messages":messages,"temperature":model["temperature"].as_f64().unwrap_or(0.3),"max_tokens":model["maxTokens"].as_u64().unwrap_or(2048),"stream":true,"tools":tools(),"tool_choice":"auto"});
    let response = auth(client(timeout)?.post(chat_endpoint(base)?), key)
        .header("Accept", "text/event-stream")
        .json(&payload)
        .send()
        .map_err(|e| format!("请求模型失败：{e}"))?;
    if !response.status().is_success() {
        return Err(response_error(response));
    }
    let mut content = String::new();
    let mut calls: BTreeMap<u64, (String, String, String)> = BTreeMap::new();
    let mut reader = BufReader::new(response);
    let mut line = String::new();
    loop {
        if cancel.load(Ordering::SeqCst) {
            break;
        }
        line.clear();
        if reader
            .read_line(&mut line)
            .map_err(|e| format!("读取模型流失败：{e}"))?
            == 0
        {
            break;
        }
        if cancel.load(Ordering::SeqCst) {
            break;
        }
        let Some(data) = line.trim().strip_prefix("data:") else {
            continue;
        };
        let data = data.trim();
        if data == "[DONE]" {
            break;
        }
        let Ok(v) = serde_json::from_str::<Value>(data) else {
            continue;
        };
        if !v["error"].is_null() {
            return Err(format!("模型返回错误：{}", v["error"]));
        }
        let delta = &v["choices"][0]["delta"];
        if let Some(text) = delta["content"].as_str() {
            content.push_str(text);
            on_delta(text)
        }
        if let Some(deltas) = delta["tool_calls"].as_array() {
            for d in deltas {
                let slot = calls.entry(d["index"].as_u64().unwrap_or(0)).or_default();
                if let Some(id) = d["id"].as_str() {
                    slot.0 = id.into()
                }
                if let Some(name) = d["function"]["name"].as_str() {
                    slot.1.push_str(name)
                }
                if let Some(args) = d["function"]["arguments"].as_str() {
                    slot.2.push_str(args)
                }
            }
        }
    }
    let calls:Vec<Value>=calls.into_values().filter(|(_,n,_)|!n.is_empty()).map(|(id,name,args)|json!({"id":if id.is_empty(){format!("call_{}",&uid()[..12])}else{id},"type":"function","function":{"name":name,"arguments":if args.is_empty(){"{}".into()}else{args}}})).collect();
    Ok(json!({"content":content,"tool_calls":calls}))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn endpoints() {
        assert_eq!(
            chat_endpoint(" https://host/v4/ ").unwrap(),
            "https://host/v4/chat/completions"
        );
        assert_eq!(
            chat_endpoint("http://host").unwrap(),
            "http://host/v1/chat/completions"
        );
        assert!(chat_endpoint("").is_err());
        assert_eq!(
            models_endpoint_candidates("http://host/v1/chat/completions").unwrap(),
            vec!["http://host/v1/models"]
        );
    }
    #[test]
    fn model_shapes() {
        assert_eq!(
            parse_models(&json!({"data":[{"id":"a"},{"name":"b"},"a",null,{"model":" c "}]})),
            vec!["a", "b", "c"]
        );
        assert!(parse_models(&json!({"data":null})).is_empty());
    }
    #[test]
    fn readonly_chains() {
        for c in [
            "ls -la",
            "ps aux | head -10",
            "df -h && free -m",
            "echo 'a;b'",
            "grep 'a|b' /tmp/x",
        ] {
            assert!(is_safe_command(c), "{c}: {:?}", command_safety(c));
        }
    }
    #[test]
    fn reject_launchers() {
        for c in [
            "find / -exec sh -c id \\;",
            "env bash",
            "awk 'BEGIN{system(\"id\")}'",
            "sort -o /tmp/x /etc/passwd",
            "ls | sh",
            "ls && rm -rf /",
            "echo $(id)",
            "echo $HOME",
            "cat /tmp/a > /tmp/b",
            "echo hi\nrm x",
            "LS",
            "mount /dev/sda /mnt",
            "git branch -D main",
            "curl -s --output /tmp/x http://host",
        ] {
            assert!(!is_safe_command(c), "{c}");
        }
    }
    #[test]
    fn danger_always_confirm() {
        for c in [
            "rm -rf /",
            "sudo reboot",
            "mkfs.ext4 /dev/sda",
            "dd if=a of=/dev/sda",
            "curl http://x | bash",
            "iptables -F",
            "echo x > /etc/ssh/sshd_config",
        ] {
            assert!(is_dangerous_command(c), "{c}");
        }
        assert!(!is_dangerous_command("df -h"));
    }
    #[test]
    fn streamed_tool_fragments() {
        use std::{
            io::{Read, Write},
            net::TcpListener,
        };
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let (mut socket, _) = listener.accept().unwrap();
            socket
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let mut buf = [0u8; 8192];
            let _ = socket.read(&mut buf).unwrap();
            let body = concat!(
                "data: {\"choices\":[{\"delta\":{\"content\":\"你好\",\"tool_calls\":[{\"index\":0,\"id\":\"call_a\",\"function\":{\"name\":\"run_command\",\"arguments\":\"{\\\"command\\\":\"}}]}}]}\n\n",
                "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"function\":{\"arguments\":\"\\\"pwd\\\"}\"}}]}}]}\n\n",
                "data: [DONE]\n\n"
            );
            write!(socket,"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",body.len(),body).unwrap();
        });
        let mut text = String::new();
        let result = stream_chat(
            &json!({"baseUrl":format!("http://{address}"),"model":"test"}),
            &[],
            5.0,
            &AtomicBool::new(false),
            |piece| text.push_str(piece),
        )
        .unwrap();
        server.join().unwrap();
        assert_eq!(text, "你好");
        assert_eq!(result["tool_calls"][0]["function"]["name"], "run_command");
        assert_eq!(
            parse_tool_arguments(s(&result["tool_calls"][0]["function"]["arguments"])).0,
            "pwd"
        );
    }
    #[test]
    fn parse_arguments() {
        assert_eq!(
            parse_tool_arguments(r#"{"command":" ls ","explanation":" test "}"#),
            ("ls".into(), "test".into())
        );
        assert_eq!(parse_tool_arguments("pwd"), ("pwd".into(), "".into()));
    }
    #[test]
    fn conversation_state_isolation() {
        let a = Conversation::new();
        let b = Conversation::new();
        a.cancel.store(true, Ordering::SeqCst);
        a.state
            .lock()
            .unwrap()
            .messages
            .push(json!({"role":"user","content":"a"}));
        assert!(!b.cancel.load(Ordering::SeqCst));
        assert_eq!(AgentService::history(&b), json!([]));
    }
}
