//! One owning SSH thread per terminal. No blocking network call holds a UI lock.
use crate::{
    transfer::{ZmodemTransfer, now},
    zmodem::{self, Link},
};
use serde_json::{Value, json};
use ssh2::{CheckResult, KeyboardInteractivePrompt, KnownHostFileKind, Prompt, Session};
use std::{
    collections::{HashMap, VecDeque},
    io::{Read, Write},
    net::{TcpStream, ToSocketAddrs},
    path::PathBuf,
    sync::{
        Arc, Condvar, Mutex,
        mpsc::{self, Receiver, SyncSender},
    },
    thread,
    time::{Duration, Instant},
};
use uuid::Uuid;
type Result<T> = std::result::Result<T, String>;
const OUTPUT_LIMIT: usize = 2 * 1024 * 1024;
const AGENT_LIMIT: usize = 4 * 1024 * 1024;
enum Command {
    Write(Vec<u8>),
    Resize(u32, u32),
    Close,
}
struct State {
    status: String,
    error: String,
    fingerprint: String,
    output: String,
    agent: String,
    last: Instant,
    typing: bool,
    alt: bool,
    challenge: Value,
    answers: Option<Option<Vec<String>>>,
    transfer: Option<ZmodemTransfer>,
    closed: bool,
    noise: Vec<String>,
    pending: String,
}
struct Terminal {
    id: String,
    profile: Value,
    state: Mutex<State>,
    wake: Condvar,
    tx: SyncSender<Command>,
    execution: Mutex<()>,
}
impl Terminal {
    fn info(&self) -> Value {
        let s = self.state.lock().unwrap();
        json!({"id":self.id,"status":s.status,"error":s.error,"fingerprint":s.fingerprint,"authChallenge":s.challenge,"host":self.profile["host"],"port":self.profile.get("port").cloned().unwrap_or(json!(22)),"username":self.profile["username"],"name":self.profile.get("name").or_else(||self.profile.get("host"))})
    }
    fn close(&self) {
        let mut s = self.state.lock().unwrap();
        s.closed = true;
        s.status = "closed".into();
        let tr = s.transfer.clone();
        drop(s);
        let _ = self.tx.try_send(Command::Close);
        if let Some(tr) = tr {
            tr.link.eof();
            tr.cancel();
        }
        self.wake.notify_all();
    }
    fn append(&self, bytes: &[u8]) {
        let text = String::from_utf8_lossy(bytes);
        let mut s = self.state.lock().unwrap();
        s.last = Instant::now();
        s.agent.push_str(&text);
        trim(&mut s.agent, AGENT_LIMIT);
        for code in ["1047", "1048", "1049", "47"] {
            if text.contains(&format!("\x1b[?{code}h")) {
                s.alt = true;
            }
            if text.contains(&format!("\x1b[?{code}l")) {
                s.alt = false;
            }
        }
        if s.noise.is_empty() {
            s.output.push_str(&text);
        } else {
            s.pending.push_str(&text);
            while let Some(i) = s.pending.find('\n') {
                let line: String = s.pending.drain(..=i).collect();
                let clean = strip_ansi(&line);
                if !s.noise.iter().any(|n| clean.trim_end().ends_with(n))
                    && !is_marker(clean.trim())
                {
                    s.output.push_str(&line);
                }
            }
        }
        trim(&mut s.output, OUTPUT_LIMIT);
        drop(s);
        self.wake.notify_all();
    }
    fn error(&self, error: String) {
        let mut s = self.state.lock().unwrap();
        if !s.closed {
            s.status = "error".into();
            s.error = error;
        }
        drop(s);
        self.wake.notify_all();
    }
}
fn trim(s: &mut String, max: usize) {
    if s.len() > max {
        let mut n = s.len() - max;
        while !s.is_char_boundary(n) {
            n += 1;
        }
        s.drain(..n);
    }
}
#[derive(Clone)]
pub struct SessionManager {
    inner: Arc<Manager>,
}
struct Manager {
    sessions: Mutex<HashMap<String, Arc<Terminal>>>,
    settings: Mutex<Value>,
}
impl SessionManager {
    pub fn new(settings: Value) -> Self {
        Self {
            inner: Arc::new(Manager {
                sessions: Mutex::new(HashMap::new()),
                settings: Mutex::new(settings),
            }),
        }
    }
    pub fn update_settings(&self, settings: Value) {
        *self.inner.settings.lock().unwrap() = settings;
    }
    pub fn session_profile(&self, id: &str) -> Option<Value> {
        self.inner
            .sessions
            .lock()
            .unwrap()
            .get(id)
            .map(|s| s.profile.clone())
    }
    fn get(&self, id: &str) -> Result<Arc<Terminal>> {
        self.inner
            .sessions
            .lock()
            .unwrap()
            .get(id)
            .cloned()
            .ok_or_else(|| "会话不存在".into())
    }
    fn start(&self, profile: Value, id: Option<String>, cols: u32, rows: u32) -> Result<Value> {
        if text(&profile, "host").trim().is_empty() || text(&profile, "username").trim().is_empty()
        {
            return Err("请填写主机地址与用户名".into());
        }
        let (tx, rx) = mpsc::sync_channel(128);
        let t = Arc::new(Terminal {
            id: id.unwrap_or_else(|| Uuid::new_v4().simple().to_string()[..12].to_owned()),
            profile,
            state: Mutex::new(State {
                status: "connecting".into(),
                error: String::new(),
                fingerprint: String::new(),
                output: String::new(),
                agent: String::new(),
                last: Instant::now(),
                typing: false,
                alt: false,
                challenge: Value::Null,
                answers: None,
                transfer: None,
                closed: false,
                noise: vec![],
                pending: String::new(),
            }),
            wake: Condvar::new(),
            tx,
            execution: Mutex::new(()),
        });
        self.inner
            .sessions
            .lock()
            .unwrap()
            .insert(t.id.clone(), t.clone());
        let result = json!({"ok":true,"session":t.info()});
        let manager = self.clone();
        thread::spawn(move || {
            if let Err(e) = run(&t, rx, &manager, cols, rows) {
                t.error(e);
            } else {
                let mut s = t.state.lock().unwrap();
                if s.status != "error" {
                    s.status = "closed".into();
                }
            }
            let s = t.state.lock().unwrap();
            if let Some(tr) = &s.transfer {
                tr.link.eof();
            }
            drop(s);
            t.wake.notify_all();
        });
        Ok(result)
    }
    pub fn poll(&self) -> Value {
        let current = self
            .inner
            .sessions
            .lock()
            .unwrap()
            .values()
            .cloned()
            .collect::<Vec<_>>();
        let mut outputs = serde_json::Map::new();
        let mut transfers = serde_json::Map::new();
        let mut sessions = Vec::new();
        for t in current {
            sessions.push(t.info());
            let mut s = t.state.lock().unwrap();
            if !s.output.is_empty() {
                outputs.insert(t.id.clone(), json!(std::mem::take(&mut s.output)));
            }
            if let Some(tr) = &s.transfer {
                transfers.insert(t.id.clone(), tr.snapshot());
            }
        }
        json!({"ok":true,"output":outputs,"sessions":sessions,"transfers":transfers,"time":now()})
    }
    pub fn dispatch(&self, method: &str, args: &[Value]) -> Option<Result<Value>> {
        let known = [
            "connect",
            "reconnect_session",
            "duplicate_session",
            "disconnect",
            "close_session",
            "shutdown_sessions",
            "ssh_write",
            "ssh_resize",
            "ssh_auth_respond",
            "zmodem_accept",
            "zmodem_cancel",
            "zmodem_dismiss",
        ];
        if !known.contains(&method) {
            return None;
        }
        Some((|| {
            let arg = |i: usize| args.get(i).cloned().unwrap_or(Value::Null);
            let id = arg(0).as_str().unwrap_or("").to_owned();
            let cols = arg(1).as_u64().unwrap_or(120).clamp(1, 4096) as u32;
            let rows = arg(2).as_u64().unwrap_or(32).clamp(1, 4096) as u32;
            match method {
                "connect" => {
                    let p = arg(0);
                    let profile = p.get("profile").cloned().unwrap_or_else(|| p.clone());
                    self.start(
                        profile,
                        None,
                        p["cols"].as_u64().unwrap_or(120).clamp(1, 4096) as u32,
                        p["rows"].as_u64().unwrap_or(32).clamp(1, 4096) as u32,
                    )
                }
                "reconnect_session" | "duplicate_session" => {
                    let t = self.get(&id)?;
                    if method == "reconnect_session" {
                        if t.state.lock().unwrap().status == "connecting" {
                            return Err("正在连接，请稍候".into());
                        }
                        t.close();
                    }
                    self.start(
                        t.profile.clone(),
                        if method == "reconnect_session" {
                            Some(id)
                        } else {
                            None
                        },
                        cols,
                        rows,
                    )
                }
                "shutdown_sessions" => {
                    let sessions = std::mem::take(&mut *self.inner.sessions.lock().unwrap());
                    for t in sessions.values() {
                        t.close();
                    }
                    Ok(json!({"ok":true}))
                }
                "close_session" => {
                    if let Some(t) = self.inner.sessions.lock().unwrap().remove(&id) {
                        t.close();
                    }
                    Ok(json!({"ok":true}))
                }
                "disconnect" => {
                    self.get(&id)?.close();
                    Ok(json!({"ok":true}))
                }
                "ssh_write" => {
                    let t = self.get(&id)?;
                    let v = arg(1);
                    let data = v.as_str().unwrap_or("");
                    {
                        let mut s = t.state.lock().unwrap();
                        if let Some(tr) = s.transfer.as_ref().filter(|tr| !tr.finished()).cloned() {
                            drop(s);
                            if data.contains('\x03') {
                                tr.cancel();
                                return Ok(json!({"ok":true}));
                            }
                            return Ok(json!({"ok":false}));
                        }
                        if s.status != "connected" || !s.noise.is_empty() {
                            return Ok(json!({"ok":false}));
                        }
                        for c in data.chars() {
                            match c {
                                '\r' | '\n' | '\x03' | '\x15' => s.typing = false,
                                '\x1b' => {}
                                _ => s.typing = true,
                            }
                        }
                    }
                    t.tx.send(Command::Write(data.as_bytes().to_vec()))
                        .map_err(|_| "SSH 连接已断开")?;
                    Ok(json!({"ok":true}))
                }
                "ssh_resize" => {
                    self.get(&id)?
                        .tx
                        .send(Command::Resize(cols, rows))
                        .map_err(|_| "SSH 连接已断开")?;
                    Ok(json!({"ok":true}))
                }
                "ssh_auth_respond" => {
                    let t = self.get(&id)?;
                    let mut s = t.state.lock().unwrap();
                    let challenge = arg(1);
                    if s.challenge.is_null()
                        || s.challenge["id"] != challenge
                        || s.answers.is_some()
                    {
                        return Err("验证请求已过期或响应无效".into());
                    }
                    let a = arg(2);
                    let answers = if a.is_null() {
                        None
                    } else {
                        let a = a.as_array().ok_or("验证响应必须为数组")?;
                        if a.len() != s.challenge["prompts"].as_array().unwrap().len()
                            || a.iter().any(|v| !v.is_string())
                        {
                            return Err("验证响应无效".into());
                        }
                        Some(a.iter().map(|v| v.as_str().unwrap().to_owned()).collect())
                    };
                    s.answers = Some(answers);
                    drop(s);
                    t.wake.notify_all();
                    Ok(json!({"ok":true}))
                }
                "zmodem_accept" => {
                    let t = self.get(&id)?;
                    let s = t.state.lock().unwrap();
                    if !s.transfer.as_ref().is_some_and(|tr| tr.accept(arg(1))) {
                        return Err("没有正在等待确认的文件传输".into());
                    }
                    Ok(json!({"ok":true}))
                }
                "zmodem_cancel" => {
                    let t = self.get(&id)?;
                    let tr = t.state.lock().unwrap().transfer.clone();
                    if let Some(tr) = tr {
                        tr.cancel();
                    }
                    Ok(json!({"ok":true}))
                }
                "zmodem_dismiss" => {
                    let t = self.get(&id)?;
                    let mut s = t.state.lock().unwrap();
                    if s.transfer.as_ref().is_some_and(ZmodemTransfer::finished) {
                        s.transfer = None;
                    }
                    Ok(json!({"ok":true}))
                }
                _ => unreachable!(),
            }
        })())
    }
    /// Interrupt only an in-flight Agent execution; never interrupt an idle/user-owned terminal.
    pub fn interrupt(&self, id: &str) -> Result<()> {
        let t = self.get(id)?;
        if t.execution.try_lock().is_ok() {
            return Ok(());
        }
        t.tx.send(Command::Write(vec![3]))
            .map_err(|_| "SSH 连接已断开".to_owned())
    }
    pub fn execute(&self, id: &str, command: &str, timeout: f64) -> Result<Value> {
        validate_command(command)?;
        let t = self.get(id)?;
        let _serial = t
            .execution
            .try_lock()
            .map_err(|_| "此终端已有 Agent 命令在执行")?;
        let deadline = Instant::now() + Duration::from_secs(12);
        let mut s = t.state.lock().unwrap();
        loop {
            let reason = blocked(&s);
            if reason.is_empty() {
                break;
            }
            if Instant::now() >= deadline {
                return Err(reason);
            }
            s = t
                .wake
                .wait_timeout(s, Duration::from_millis(120))
                .unwrap()
                .0;
        }
        let token = Uuid::new_v4().simple().to_string()[..16].to_owned();
        let start = format!("__YHS_{token}_START__");
        let end = format!("__YHS_{token}_END__");
        let start_line = format!("printf '\\n%s%s\\n' __YH S_{token}_START__");
        // eval receives one safely quoted argument: malformed multiline syntax cannot eat
        // the end marker or strand the interactive shell in a continuation prompt.
        let eval = format!("eval {}", shell_quote(command));
        let end_line = format!("printf '\\n%s%s %d\\n' __YH S_{token}_END__ \"$?\"");
        s.agent.clear();
        s.noise = vec![start_line.clone(), eval.clone(), end_line.clone()];
        s.output.push_str(command);
        s.output.push_str("\r\n");
        drop(s);
        let script = format!("{start_line}\n{eval}\n{end_line}\n");
        if t.tx.send(Command::Write(script.into_bytes())).is_err() {
            return Err("SSH 连接已断开".into());
        }
        let limit = if timeout.is_finite() {
            timeout.clamp(1., 86400.)
        } else {
            90.
        };
        let deadline = Instant::now() + Duration::from_secs_f64(limit);
        let mut s = t.state.lock().unwrap();
        let mut rc = None;
        loop {
            let plain = strip_ansi(&s.agent);
            if let Some((_, tail)) = plain.split_once(&end) {
                if let Some((line, _)) = tail.split_once('\n') {
                    if let Ok(code) = line.trim().parse::<i32>() {
                        rc = Some(code);
                        break;
                    }
                }
            }
            if s.status != "connected" || Instant::now() >= deadline {
                break;
            }
            s = t
                .wake
                .wait_timeout(s, Duration::from_millis(100))
                .unwrap()
                .0;
        }
        let raw = strip_ansi(&s.agent);
        let body = raw
            .split_once(&start)
            .map(|(_, s)| s)
            .unwrap_or(&raw)
            .split(&end)
            .next()
            .unwrap_or("");
        let output = body
            .lines()
            .filter(|line| {
                !is_marker(line.trim()) && !s.noise.iter().any(|n| line.trim_end().ends_with(n))
            })
            .collect::<Vec<_>>()
            .join("\n")
            .trim()
            .to_owned();
        s.noise.clear();
        let pending = std::mem::take(&mut s.pending);
        s.output.push_str(&pending);
        let connected = s.status == "connected";
        drop(s);
        if !connected {
            return Err("SSH 连接已断开".into());
        }
        if rc.is_none() {
            let _ = t.tx.send(Command::Write(vec![3]));
        }
        Ok(
            json!({"output":if rc.is_none(){format!("{output}\n[命令超时，已在终端发送 Ctrl-C]")}else{output},"exitCode":rc.unwrap_or(-1),"timedOut":rc.is_none()}),
        )
    }
}
fn text<'a>(v: &'a Value, key: &str) -> &'a str {
    v[key].as_str().unwrap_or("")
}
fn shell_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}
fn is_marker(s: &str) -> bool {
    s.starts_with("__YHS_") && (s.contains("_START__") || s.contains("_END__"))
}
pub fn strip_ansi(s: &str) -> String {
    let re = regex::Regex::new(
        r"\x1b\[[0-?]*[ -/]*[@-~]|\x1b\][^\x07]*(?:\x07|\x1b\\)|\x1b[@-Z\\-_]|\r",
    )
    .unwrap();
    re.replace_all(s, "").into_owned()
}
fn blocked(s: &State) -> String {
    if s.closed || s.status != "connected" {
        "SSH 连接已断开".into()
    } else if s.transfer.as_ref().is_some_and(|t| !t.finished()) {
        "正在传输文件（ZMODEM），请等待结束".into()
    } else if s.typing {
        "用户正在终端输入，请先按 Enter 或 Ctrl-C".into()
    } else if s.alt {
        "终端正在运行全屏程序，请先退出".into()
    } else if s.last.elapsed() < Duration::from_millis(400) {
        "终端还在输出".into()
    } else {
        let plain = strip_ansi(&s.agent);
        let last = plain
            .lines()
            .rev()
            .find(|l| !l.trim().is_empty())
            .unwrap_or("")
            .trim_end();
        if last.ends_with(['#', '$', '%', '❯']) {
            String::new()
        } else {
            "终端停在非 shell 提示符状态".into()
        }
    }
}
pub fn validate_command(s: &str) -> Result<()> {
    if s.trim().is_empty() {
        return Err("命令为空".into());
    }
    if s.contains('\0')
        || s.chars()
            .any(|c| c < ' ' && !matches!(c, '\t' | '\r' | '\n'))
    {
        return Err("命令含终端控制字符".into());
    }
    let mut quote = '\0';
    let mut escaped = false;
    for c in s.chars() {
        if escaped {
            escaped = false;
            continue;
        }
        if c == '\\' && quote != '\'' {
            escaped = true;
            continue;
        }
        if quote == '\0' && matches!(c, '\'' | '"') {
            quote = c;
        } else if quote == c {
            quote = '\0';
        }
    }
    if quote != '\0' {
        return Err("命令引号没有闭合".into());
    }
    if escaped {
        return Err("命令以反斜杠续行结尾".into());
    }
    if ["&&", "||", "|", "("]
        .iter()
        .any(|t| s.trim_end().ends_with(t))
    {
        return Err("命令尚未补全".into());
    }
    Ok(())
}
struct Auth {
    terminal: Arc<Terminal>,
    password: Option<String>,
    failure: Option<String>,
}
impl KeyboardInteractivePrompt for Auth {
    fn prompt<'a>(
        &mut self,
        user: &str,
        instructions: &str,
        prompts: &[Prompt<'a>],
    ) -> Vec<String> {
        let mut answers = vec![String::new(); prompts.len()];
        let mut indexes = Vec::new();
        let mut pending = Vec::new();
        for (i, p) in prompts.iter().enumerate() {
            let lower = p.text.to_lowercase();
            if !p.echo
                && self.password.is_some()
                && (lower.contains("password") || lower.contains("密码") || lower.contains("口令"))
                && !lower.contains("otp")
                && !lower.contains("token")
                && !lower.contains("verification")
            {
                answers[i] = self.password.take().unwrap();
            } else {
                indexes.push(i);
                pending.push(json!({"text":p.text,"echo":p.echo}));
            }
        }
        if indexes.is_empty() {
            return answers;
        }
        let id = Uuid::new_v4().simple().to_string();
        let mut s = self.terminal.state.lock().unwrap();
        s.challenge = json!({"id":id,"title":if user.is_empty(){"二次验证"}else{user},"instructions":instructions,"prompts":pending});
        s.answers = None;
        let deadline = Instant::now() + Duration::from_secs(180);
        while s.answers.is_none() && !s.closed && Instant::now() < deadline {
            s = self
                .terminal
                .wake
                .wait_timeout(s, Duration::from_millis(250))
                .unwrap()
                .0;
        }
        let reply = s.answers.take();
        s.challenge = Value::Null;
        drop(s);
        match reply {
            Some(Some(a)) => {
                for (i, v) in indexes.into_iter().zip(a) {
                    answers[i] = v;
                }
            }
            _ => self.failure = Some("二次验证已取消或等待超时".into()),
        }
        answers
    }
}
fn run(
    t: &Arc<Terminal>,
    rx: Receiver<Command>,
    manager: &SessionManager,
    cols: u32,
    rows: u32,
) -> Result<()> {
    let p = &t.profile;
    let host = text(p, "host");
    let port = p["port"].as_u64().unwrap_or(22);
    if port == 0 || port > 65535 {
        return Err("SSH 端口无效".into());
    }
    let addresses = (host, port as u16)
        .to_socket_addrs()
        .map_err(|e| format!("无法解析主机：{e}"))?;
    let mut tcp = None;
    let mut last = String::new();
    for a in addresses {
        match TcpStream::connect_timeout(&a, Duration::from_secs(15)) {
            Ok(s) => {
                tcp = Some(s);
                break;
            }
            Err(e) => last = e.to_string(),
        }
    }
    let tcp = tcp.ok_or_else(|| format!("无法连接主机：{last}"))?;
    tcp.set_read_timeout(Some(Duration::from_secs(30)))
        .map_err(|e| e.to_string())?;
    tcp.set_write_timeout(Some(Duration::from_secs(30)))
        .map_err(|e| e.to_string())?;
    let mut ssh = Session::new().map_err(|e| e.to_string())?;
    ssh.set_tcp_stream(tcp);
    ssh.set_timeout(30_000);
    ssh.handshake().map_err(|e| format!("SSH 握手失败：{e}"))?;
    let settings = manager.inner.settings.lock().unwrap().clone();
    verify_host(&ssh, host, port as u16, &settings)?;
    t.state.lock().unwrap().fingerprint = ssh
        .host_key_hash(ssh2::HashType::Sha256)
        .map(|b| {
            b.iter()
                .map(|v| format!("{v:02x}"))
                .collect::<Vec<_>>()
                .join(":")
        })
        .unwrap_or_default();
    let user = text(p, "username");
    let auth = text(p, "auth");
    let mut last_auth = String::new();
    match auth {
        "none" => {
            let _ = ssh.auth_methods(user);
        }
        "key" | "key_mfa" => {
            ssh.userauth_pubkey_file(
                user,
                None,
                &PathBuf::from(text(p, "keyPath")),
                p["passphrase"].as_str().filter(|v| !v.is_empty()),
            )
            .unwrap_or_else(|e| {
                last_auth = e.to_string();
            });
        }
        "agent" => {
            let mut agent = ssh.agent().map_err(|e| e.to_string())?;
            agent
                .connect()
                .map_err(|e| format!("无法连接 SSH agent：{e}"))?;
            agent.list_identities().map_err(|e| e.to_string())?;
            for identity in agent.identities().map_err(|e| e.to_string())? {
                match agent.userauth(user, &identity) {
                    Ok(()) => break,
                    Err(e) => last_auth = e.to_string(),
                }
            }
        }
        _ => {
            if let Err(e) = ssh.userauth_password(user, text(p, "password")) {
                last_auth = e.to_string();
            }
        }
    }
    if !ssh.authenticated() && auth != "none" {
        let methods = ssh.auth_methods(user).unwrap_or("").to_owned();
        if methods.contains("keyboard-interactive") {
            ssh.set_timeout(200_000);
            let mut handler = Auth {
                terminal: t.clone(),
                password: if matches!(auth, "key" | "key_mfa" | "agent") {
                    None
                } else {
                    Some(text(p, "password").to_owned())
                },
                failure: None,
            };
            if let Err(e) = ssh.userauth_keyboard_interactive(user, &mut handler) {
                last_auth = e.to_string();
            }
            if let Some(e) = handler.failure {
                return Err(e);
            }
        }
    }
    if !ssh.authenticated() {
        return Err(format!("SSH 认证未完成（不一定是密码错误）：{last_auth}"));
    }
    ssh.set_timeout(30_000);
    let mut channel = ssh.channel_session().map_err(|e| e.to_string())?;
    channel
        .request_pty("xterm-256color", None, Some((cols, rows, 0, 0)))
        .map_err(|e| e.to_string())?;
    channel.shell().map_err(|e| e.to_string())?;
    ssh.set_keepalive(true, 30);
    ssh.set_blocking(false);
    {
        let mut s = t.state.lock().unwrap();
        if s.closed {
            return Ok(());
        }
        s.status = "connected".into();
    }
    t.wake.notify_all();
    let mut pending = VecDeque::<Vec<u8>>::new();
    let mut write_offset = 0;
    let mut detection = Vec::new();
    let mut utf8 = Vec::new();
    let mut active: Option<ZmodemTransfer> = None;
    let mut buf = [0; 32768];
    let mut eof = false;
    loop {
        while pending.len() < 32 {
            let Ok(cmd) = rx.try_recv() else {
                break;
            };
            match cmd {
                Command::Write(b) => pending.push_back(b),
                Command::Resize(c, r) => {
                    let _ = channel.request_pty_size(c, r, None, None);
                }
                Command::Close => {
                    if let Some(tr) = &active {
                        tr.link.eof();
                    }
                    let _ = channel.close();
                    return Ok(());
                }
            }
        }
        if t.state.lock().unwrap().closed {
            return Ok(());
        }
        let mut busy = false;
        if let Some(front) = pending.front() {
            match channel.write(&front[write_offset..]) {
                Ok(0) => {}
                Ok(n) => {
                    write_offset += n;
                    busy = true;
                    if write_offset == front.len() {
                        pending.pop_front();
                        write_offset = 0;
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {}
                Err(e) => return Err(format!("SSH 写入失败：{e}")),
            }
        }
        if active.as_ref().is_some_and(ZmodemTransfer::finished) {
            let tr = active.take().unwrap();
            let left = tr.link.leftover();
            if !left.is_empty() {
                emit_utf8(t, &mut utf8, &left);
            }
            t.append(
                format!(
                    "\r\n[{}]\r\n",
                    tr.snapshot()["message"]
                        .as_str()
                        .filter(|s| !s.is_empty())
                        .unwrap_or("ZMODEM 传输结束")
                )
                .as_bytes(),
            );
        }
        match channel.read(&mut buf) {
            Ok(0) => {
                if channel.eof() {
                    eof = true;
                }
            }
            Ok(n) => {
                busy = true;
                if let Some(tr) = &active {
                    tr.link.feed(&buf[..n]);
                } else {
                    detection.extend_from_slice(&buf[..n]);
                    if let Some(i) = zmodem::detect(&detection) {
                        emit_utf8(t, &mut utf8, &detection[..i]);
                        let tx = t.tx.clone();
                        let weak = Arc::downgrade(t);
                        let link = Link::new(move |bytes| {
                            let mut cmd = Command::Write(bytes);
                            loop {
                                if weak
                                    .upgrade()
                                    .is_none_or(|t| t.state.lock().unwrap().closed)
                                {
                                    return Err("SSH 连接已断开".into());
                                }
                                match tx.try_send(cmd) {
                                    Ok(()) => return Ok(()),
                                    Err(mpsc::TrySendError::Full(c)) => {
                                        cmd = c;
                                        thread::sleep(Duration::from_millis(8));
                                    }
                                    Err(mpsc::TrySendError::Disconnected(_)) => {
                                        return Err("SSH 连接已断开".into());
                                    }
                                }
                            }
                        });
                        link.feed(&detection[i..]);
                        detection.clear();
                        let config = manager.inner.settings.lock().unwrap().clone();
                        let config = config.get("transfer").cloned().unwrap_or(config);
                        let tr = ZmodemTransfer::start(link, config);
                        t.state.lock().unwrap().transfer = Some(tr.clone());
                        active = Some(tr);
                    } else {
                        let keep = partial_handshake(&detection);
                        let n = detection.len() - keep;
                        emit_utf8(t, &mut utf8, &detection[..n]);
                        detection.drain(..n);
                    }
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {}
            Err(e) => return Err(format!("SSH 读取失败：{e}")),
        }
        if eof {
            if let Some(tr) = &active {
                tr.link.eof();
            }
            if !detection.is_empty() {
                emit_utf8(t, &mut utf8, &detection);
            }
            if !utf8.is_empty() {
                t.append(&utf8);
            }
            return Ok(());
        }
        let _ = ssh.keepalive_send();
        if !busy {
            thread::sleep(Duration::from_millis(8));
        }
    }
}
fn emit_utf8(t: &Terminal, pending: &mut Vec<u8>, bytes: &[u8]) {
    pending.extend_from_slice(bytes);
    loop {
        match std::str::from_utf8(pending) {
            Ok(_) => {
                t.append(pending);
                pending.clear();
                break;
            }
            Err(e) => {
                let valid = e.valid_up_to();
                if valid > 0 {
                    t.append(&pending[..valid]);
                    pending.drain(..valid);
                }
                if let Some(n) = e.error_len() {
                    t.append("�".as_bytes());
                    pending.drain(..n);
                } else {
                    break;
                }
            }
        }
    }
}
fn partial_handshake(b: &[u8]) -> usize {
    let signatures: [&[u8]; 10] = [
        b"**\x18B00",
        b"**\x18B01",
        b"*\x18A\x00",
        b"*\x18A\x01",
        b"*\x18C\x00",
        b"*\x18C\x01",
        b"*\x18A\x18@",
        b"*\x18A\x18A",
        b"*\x18C\x18@",
        b"*\x18C\x18A",
    ];
    (1..=b.len().min(5))
        .rev()
        .find(|n| signatures.iter().any(|s| s.starts_with(&b[b.len() - n..])))
        .unwrap_or(0)
}
fn verify_host(ssh: &Session, host: &str, port: u16, settings: &Value) -> Result<()> {
    // Serialize read/check/write to prevent a concurrent first-connect replacing trust.
    static LOCK: Mutex<()> = Mutex::new(());
    let _lock = LOCK.lock().unwrap();
    let path = settings["knownHostsPath"]
        .as_str()
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            std::env::var_os("USERPROFILE")
                .or_else(|| std::env::var_os("HOME"))
                .map(PathBuf::from)
                .unwrap_or_else(|| PathBuf::from("."))
                .join(".ssh")
                .join("known_hosts")
        });
    let mut known = ssh.known_hosts().map_err(|e| e.to_string())?;
    if path.exists() {
        known
            .read_file(&path, KnownHostFileKind::OpenSSH)
            .map_err(|e| format!("无法读取 known_hosts：{e}"))?;
    }
    let (key, kind) = ssh.host_key().ok_or("服务器没有提供主机密钥")?;
    match known.check_port(host, port, key) {
        CheckResult::Match => Ok(()),
        CheckResult::Mismatch => Err(
            "主机密钥校验失败：服务器密钥已变更，已拒绝连接；请独立核实后更新 known_hosts".into(),
        ),
        CheckResult::Failure => Err("主机密钥校验失败".into()),
        CheckResult::NotFound => {
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
            }
            let name = if port == 22 {
                host.to_owned()
            } else {
                format!("[{host}]:{port}")
            };
            known
                .add(&name, key, "yhShell first-use trust", kind.into())
                .map_err(|e| e.to_string())?;
            known
                .write_file(&path, KnownHostFileKind::OpenSSH)
                .map_err(|e| format!("无法保存主机信任记录：{e}"))?;
            Ok(())
        }
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn command_safety() {
        for c in ["echo '", "echo x |", "echo \\", "echo \x03"] {
            assert!(validate_command(c).is_err(), "{c:?}");
        }
        for c in [
            "echo 'a b'",
            "printf '%s' \"x\"",
            "if true; then echo ok; fi",
            "echo $(uname)",
        ] {
            assert!(validate_command(c).is_ok());
        }
        assert_eq!(shell_quote("a'b"), "'a'\\''b'");
    }
    #[test]
    fn handshake_chunks() {
        let h = b"**\x18B00000000000000\r\n";
        for split in 1..6 {
            assert_eq!(partial_handshake(&h[..split]), split);
            let mut tail = h[..split].to_vec();
            tail.extend(&h[split..]);
            assert_eq!(zmodem::detect(&tail), Some(0));
        }
        assert_eq!(partial_handshake(b"shell$ "), 0);
    }
    #[test]
    fn ansi() {
        assert_eq!(strip_ansi("\x1b[31mred\x1b[0m\r"), "red");
    }
}
