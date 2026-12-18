//! One owning SSH thread per connection, with independent channels for each terminal.
use crate::{
    transfer::{ZmodemTransfer, now},
    zmodem::{self, Link},
};
use base64::{Engine as _, engine::general_purpose::STANDARD_NO_PAD};
use serde_json::{Value, json};
use ssh2::{BlockDirections, Channel, CheckResult, KeyboardInteractivePrompt, KnownHostFileKind, Prompt, Session};
use std::{
    collections::{HashMap, VecDeque},
    io::{Read, Write},
    net::{TcpStream, ToSocketAddrs},
    path::PathBuf,
    sync::{
        Arc, Condvar, Mutex,
        atomic::{AtomicBool, Ordering},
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
struct OpenTerminal {
    terminal: Arc<Terminal>,
    rx: Receiver<Command>,
    cols: u32,
    rows: u32,
}
type OpenQueue = Arc<Mutex<Option<VecDeque<OpenTerminal>>>>;

struct Terminal {
    id: String,
    profile: Value,
    opens: OpenQueue,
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
    pub fn test_connection(&self, profile: &Value) -> Result<bool> {
        let settings = self.inner.settings.lock().unwrap().clone();
        let ssh = connect_ssh(profile, &settings)?;
        Ok(authenticate(&ssh, profile, None)? == AuthOutcome::Authenticated)
    }
    pub fn reconnect(&self, id: &str, cols: u32, rows: u32, profile: Value) -> Result<Value> {
        let t = self.get(id)?;
        if t.state.lock().unwrap().status == "connecting" {
            return Err("正在连接，请稍候".into());
        }
        t.close();
        self.start(profile, Some(id.to_owned()), cols, rows)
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
    fn terminal(
        &self,
        profile: Value,
        id: Option<String>,
        opens: OpenQueue,
        fingerprint: String,
    ) -> (Arc<Terminal>, Receiver<Command>) {
        let (tx, rx) = mpsc::sync_channel(128);
        let t = Arc::new(Terminal {
            id: id.unwrap_or_else(|| Uuid::new_v4().simple().to_string()[..12].to_owned()),
            profile,
            opens,
            state: Mutex::new(State {
                status: "connecting".into(),
                error: String::new(),
                fingerprint,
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
        (t, rx)
    }
    fn start(&self, profile: Value, id: Option<String>, cols: u32, rows: u32) -> Result<Value> {
        if text(&profile, "host").trim().is_empty() || text(&profile, "username").trim().is_empty()
        {
            return Err("请填写主机地址与用户名".into());
        }
        let opens = Arc::new(Mutex::new(Some(VecDeque::new())));
        let (t, rx) = self.terminal(profile, id, opens, String::new());
        let result = json!({"ok":true,"session":t.info()});
        let manager = self.clone();
        thread::spawn(move || {
            if let Err(e) = run(&t, rx, &manager, cols, rows) {
                t.error(e);
            }
        });
        Ok(result)
    }
    fn duplicate(&self, source: &Terminal, cols: u32, rows: u32) -> Result<Value> {
        let fingerprint = {
            let s = source.state.lock().unwrap();
            if s.status != "connected" {
                return Err("原会话未连接，请连接后再复制".into());
            }
            s.fingerprint.clone()
        };
        let mut opens = source.opens.lock().unwrap();
        let queue = opens.as_mut().ok_or("原 SSH 连接已断开，请重新连接后再复制")?;
        let (terminal, rx) = self.terminal(source.profile.clone(), None, source.opens.clone(), fingerprint);
        let result = json!({"ok":true,"session":terminal.info()});
        queue.push_back(OpenTerminal { terminal, rx, cols, rows });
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
                "duplicate_session" => {
                    let t = self.get(&id)?;
                    self.duplicate(&t, cols, rows)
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
    pub fn execute(&self, id: &str, command: &str, timeout: f64, cancel: &AtomicBool) -> Result<Value> {
        self.execute_with_wait_hook(id, command, timeout, cancel, || {})
    }
    fn execute_with_wait_hook(
        &self,
        id: &str,
        command: &str,
        timeout: f64,
        cancel: &AtomicBool,
        mut on_execution_busy: impl FnMut(),
    ) -> Result<Value> {
        let cancelled = || cancel.load(Ordering::SeqCst);
        let skipped = || json!({"output":"命令已取消，未执行。","exitCode":null,"cancelled":true,"started":false});
        if cancelled() {
            return Ok(skipped());
        }
        validate_command(command)?;
        let t = self.get(id)?;
        let deadline = Instant::now() + Duration::from_secs(12);
        let _serial = loop {
            if cancelled() {
                return Ok(skipped());
            }
            match t.execution.try_lock() {
                Ok(guard) => break guard,
                Err(std::sync::TryLockError::Poisoned(_)) => return Err("终端执行锁不可用".into()),
                Err(std::sync::TryLockError::WouldBlock) if Instant::now() >= deadline => {
                    return Err("此终端已有 Agent 命令在执行".into());
                }
                Err(std::sync::TryLockError::WouldBlock) => {
                    on_execution_busy();
                    thread::sleep(Duration::from_millis(40));
                }
            }
        };
        let mut s = t.state.lock().unwrap();
        loop {
            if cancelled() {
                return Ok(skipped());
            }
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
        let script = format!("{start_line}\n{eval}\n{end_line}\n");
        if cancelled() {
            return Ok(skipped());
        }
        t.tx.try_send(Command::Write(script.into_bytes())).map_err(|e| match e {
            mpsc::TrySendError::Full(_) => "终端输入队列已满",
            mpsc::TrySendError::Disconnected(_) => "SSH 连接已断开",
        })?;
        s.agent.clear();
        s.noise = vec![start_line, eval, end_line];
        s.output.push_str(command);
        s.output.push_str("\r\n");
        drop(s);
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
            if s.status != "connected" || cancelled() || Instant::now() >= deadline {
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
        let stopped = rc.is_none() && cancelled();
        let timed_out = rc.is_none() && !stopped;
        let output = if rc.is_none() {
            t.tx.try_send(Command::Write(vec![3])).map_err(|_| "无法向终端发送中断信号")?;
            let reason = if stopped { "命令已取消" } else { "命令超时" };
            format!("{output}\n[{reason}，已向终端排队发送 Ctrl-C]")
        } else {
            output
        };
        Ok(json!({"output":output,"exitCode":rc,"timedOut":timed_out,"cancelled":stopped,"started":true}))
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
fn is_password_prompt(text: &str) -> bool {
    let text = text.to_lowercase();
    ["password", "密码", "口令"]
        .iter()
        .any(|v| text.contains(v))
        && ![
            "otp",
            "token",
            "verification",
            "one-time",
            "one time",
            "passcode",
            "验证码",
            "动态",
            "一次性",
            "令牌",
        ]
        .iter()
        .any(|v| text.contains(v))
}

#[derive(PartialEq, Eq)]
enum AuthOutcome {
    Authenticated,
    InteractionRequired,
}

struct Auth<'t> {
    terminal: Option<&'t Terminal>,
    password: Option<String>,
    failure: Option<String>,
    interaction_required: bool,
}
impl KeyboardInteractivePrompt for Auth<'_> {
    fn prompt<'a>(
        &mut self,
        user: &str,
        instructions: &str,
        prompts: &[Prompt<'a>],
    ) -> Vec<String> {
        let mut answers = vec![String::new(); prompts.len()];
        if self.interaction_required {
            return answers;
        }
        if self.failure.is_some() || self.terminal.is_some_and(|t| t.state.lock().unwrap().closed) {
            self.failure.get_or_insert_with(|| "二次验证已取消".into());
            return answers;
        }
        let mut indexes = Vec::new();
        let mut pending = Vec::new();
        for (i, p) in prompts.iter().enumerate() {
            if !p.echo && self.password.is_some() && is_password_prompt(&p.text) {
                answers[i] = self.password.take().unwrap();
            } else {
                indexes.push(i);
                pending.push(json!({"text":p.text,"echo":p.echo}));
            }
        }
        if indexes.is_empty() {
            return answers;
        }
        let Some(terminal) = self.terminal else {
            self.interaction_required = true;
            return vec![String::new(); prompts.len()];
        };
        let id = Uuid::new_v4().simple().to_string();
        let mut s = terminal.state.lock().unwrap();
        s.challenge = json!({"id":id,"title":if user.is_empty(){"二次验证"}else{user},"instructions":instructions,"prompts":pending});
        s.answers = None;
        let deadline = Instant::now() + Duration::from_secs(180);
        while s.answers.is_none() && !s.closed && Instant::now() < deadline {
            s = terminal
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
fn connect_ssh(p: &Value, settings: &Value) -> Result<Session> {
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
    ssh.handshake().map_err(|e| {
        let kex = ssh.supported_algs(ssh2::MethodType::Kex).unwrap_or_default().join(", ");
        let hostkeys = ssh.supported_algs(ssh2::MethodType::HostKey).unwrap_or_default().join(", ");
        format!("SSH 握手失败（尚未进入密码/MFA 认证）：{e}；客户端密钥交换：{kex}；主机密钥：{hostkeys}")
    })?;
    if p["skipHostKeyVerification"].as_bool() != Some(true) {
        verify_host(&ssh, host, port as u16, settings)?;
    }
    Ok(ssh)
}

fn auth_methods(ssh: &Session, user: &str) -> Result<String> {
    let methods = ssh.auth_methods(user);
    if ssh.authenticated() {
        return Ok(String::new());
    }
    methods.map(str::to_owned).map_err(|e| format!("无法获取服务器支持的 SSH 认证方式：{e}"))
}

fn supports_auth(methods: &str, method: &str) -> bool {
    methods.split(',').any(|item| item == method)
}

fn authenticate(ssh: &Session, p: &Value, terminal: Option<&Terminal>) -> Result<AuthOutcome> {
    let user = text(p, "username");
    let auth = text(p, "auth");
    let password = text(p, "password");
    let mut last_auth = String::new();
    let mut advertised = None;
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
            let methods = auth_methods(ssh, user)?;
            if ssh.authenticated() {
                return Ok(AuthOutcome::Authenticated);
            }
            if supports_auth(&methods, "password") && !password.is_empty() {
                if let Err(e) = ssh.userauth_password(user, password) {
                    last_auth = format!("密码认证：{e}");
                }
            } else {
                if supports_auth(&methods, "password") {
                    last_auth = "请填写登录密码".into();
                }
                advertised = Some(methods);
            }
        }
    }
    if !ssh.authenticated() && auth != "none" {
        let methods = match advertised {
            Some(methods) => methods,
            None => auth_methods(ssh, user).map_err(|e| {
                if last_auth.is_empty() { e } else { format!("{e}；{last_auth}") }
            })?,
        };
        if supports_auth(&methods, "keyboard-interactive") {
            if terminal.is_some() {
                ssh.set_timeout(200_000);
            }
            let mut handler = Auth {
                terminal,
                password: (!matches!(auth, "key" | "key_mfa" | "agent") && !password.is_empty())
                    .then(|| password.to_owned()),
                failure: None,
                interaction_required: false,
            };
            let result = ssh.userauth_keyboard_interactive(user, &mut handler);
            if let Some(e) = handler.failure {
                return Err(e);
            }
            if handler.interaction_required && !ssh.authenticated() {
                return Ok(AuthOutcome::InteractionRequired);
            }
            if let Err(e) = result {
                if !last_auth.is_empty() {
                    last_auth.push_str("；");
                }
                last_auth.push_str(&format!("交互式认证：{e}"));
            }
        } else if last_auth.is_empty() {
            last_auth = format!("当前认证方式不可用；服务器提供：{methods}");
        }
    }
    if !ssh.authenticated() {
        if last_auth.is_empty() {
            last_auth = "服务器未接受当前认证方式".into();
        }
        return Err(format!("SSH 认证未完成：{last_auth}"));
    }
    Ok(AuthOutcome::Authenticated)
}

fn run(
    t: &Arc<Terminal>,
    rx: Receiver<Command>,
    manager: &SessionManager,
    cols: u32,
    rows: u32,
) -> Result<()> {
    let settings = manager.inner.settings.lock().unwrap().clone();
    let ssh = connect_ssh(&t.profile, &settings)?;
    t.state.lock().unwrap().fingerprint = ssh
        .host_key_hash(ssh2::HashType::Sha256)
        .map(|b| {
            b.iter()
                .map(|v| format!("{v:02x}"))
                .collect::<Vec<_>>()
                .join(":")
        })
        .unwrap_or_default();
    authenticate(&ssh, &t.profile, Some(t.as_ref()))?;
    ssh.set_timeout(30_000);
    let first = open_shell(&ssh, OpenTerminal { terminal: t.clone(), rx, cols, rows })?;
    ssh.set_timeout(5_000);
    ssh.set_keepalive(true, 30);
    ssh.set_blocking(false);
    let mut channels: Vec<_> = first.into_iter().collect();
    let mut closing: Vec<Channel> = Vec::new();
    loop {
        closing.retain_mut(|channel| {
            retry_outbound(&ssh, || channel.close(), would_block)
                .is_err_and(|e| would_block(&e))
        });
        let next = {
            let mut opens = t.opens.lock().unwrap();
            let next = opens.as_mut().and_then(VecDeque::pop_front);
            if channels.is_empty() && next.is_none() {
                *opens = None;
                return Ok(());
            }
            next
        };

        if let Some(request) = next {
            ssh.set_blocking(true);
            let terminal = request.terminal.clone();
            let opened = open_shell(&ssh, request);
            ssh.set_blocking(false);
            match opened {
                Ok(Some(channel)) => channels.push(channel),
                Ok(None) => {}
                Err(e) => terminal.error(format!("无法在原 SSH 连接上打开新终端：{e}")),
            }
        }
        let mut busy = false;
        let mut index = 0;
        while index < channels.len() {
            match channels[index].step(&ssh, manager) {
                Ok(Some(progress)) => {
                    busy |= progress;
                    index += 1;
                }
                result => {
                    let io = channels.swap_remove(index);
                    io.finish(result.err());
                    closing.push(io.channel);
                }
            }
        }
        let _ = ssh.keepalive_send();
        if !busy {
            thread::sleep(Duration::from_millis(8));
        }
    }
}

fn would_block(error: &ssh2::Error) -> bool {
    error.code() == ssh2::ErrorCode::Session(-37)
}

fn retry_outbound<T, E>(
    ssh: &Session,
    mut operation: impl FnMut() -> std::result::Result<T, E>,
    blocked: impl Fn(&E) -> bool,
) -> std::result::Result<T, E> {
    let result = operation();
    // A partial packet must be finished by the same operation before switching channels.
    if result.as_ref().is_err_and(blocked)
        && matches!(ssh.block_directions(), BlockDirections::Outbound | BlockDirections::Both)
    {
        ssh.set_blocking(true);
        let result = operation();
        ssh.set_blocking(false);
        return result;
    }
    result
}

fn open_shell(ssh: &Session, request: OpenTerminal) -> Result<Option<TerminalIo>> {
    let OpenTerminal { terminal, rx, cols, rows } = request;
    if terminal.state.lock().unwrap().closed {
        return Ok(None);
    }
    let mut channel = ssh.channel_session().map_err(|e| e.to_string())?;
    channel
        .request_pty("xterm-256color", None, Some((cols, rows, 0, 0)))
        .map_err(|e| e.to_string())?;
    channel.shell().map_err(|e| e.to_string())?;
    {
        let mut s = terminal.state.lock().unwrap();
        if !s.closed {
            s.status = "connected".into();
        }
    }
    terminal.wake.notify_all();
    Ok(Some(TerminalIo {
        terminal, rx, channel,
        pending: VecDeque::new(),
        write_offset: 0,
        detection: Vec::new(),
        utf8: Vec::new(),
        active: None,
    }))
}

struct TerminalIo {
    terminal: Arc<Terminal>,
    rx: Receiver<Command>,
    channel: Channel,
    pending: VecDeque<Vec<u8>>,
    write_offset: usize,
    detection: Vec<u8>,
    utf8: Vec<u8>,
    active: Option<ZmodemTransfer>,
}
impl TerminalIo {
    fn finish(&self, error: Option<String>) {
        let mut state = self.terminal.state.lock().unwrap();
        if !state.closed {
            if let Some(error) = error {
                state.status = "error".into();
                state.error = error;
            } else {
                state.status = "closed".into();
            }
        }
        if let Some(tr) = &state.transfer {
            tr.link.eof();
        }
        drop(state);
        self.terminal.wake.notify_all();
    }

    fn step(&mut self, ssh: &Session, manager: &SessionManager) -> Result<Option<bool>> {
        let Self { terminal: t, rx, channel, pending, write_offset, detection, utf8, active } = self;
        let mut buf = [0; 32768];
        let mut eof = false;
        while pending.len() < 32 {
            let Ok(cmd) = rx.try_recv() else {
                break;
            };
            match cmd {
                Command::Write(b) if b.is_empty() => {},
                Command::Write(b) => pending.push_back(b),
                Command::Resize(c, r) => {
                    let _ = retry_outbound(ssh, || channel.request_pty_size(c, r, None, None), would_block);
                }
                Command::Close => return Ok(None),
            }
        }
        if t.state.lock().unwrap().closed {
            return Ok(None);
        }
        let mut busy = false;
        if let Some(front) = pending.front() {
            match retry_outbound(ssh, || channel.write(&front[*write_offset..]), |e| {
                e.kind() == std::io::ErrorKind::WouldBlock
            }) {
                Ok(0) => {}
                Ok(n) => {
                    *write_offset += n;
                    busy = true;
                    if *write_offset == front.len() {
                        pending.pop_front();
                        *write_offset = 0;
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
                emit_utf8(t, utf8, &left);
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
        match retry_outbound(ssh, || channel.read(&mut buf), |e| {
            e.kind() == std::io::ErrorKind::WouldBlock
        }) {
            Ok(0) => {
                if channel.eof() {
                    eof = true;
                }
            }
            Ok(n) => {
                busy = true;
                if let Some(tr) = active.as_ref() {
                    tr.link.feed(&buf[..n]);
                } else {
                    detection.extend_from_slice(&buf[..n]);
                    if let Some(i) = zmodem::detect(detection) {
                        emit_utf8(t, utf8, &detection[..i]);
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
                        let settings = manager.inner.settings.lock().unwrap().clone();
                        let tr = ZmodemTransfer::start(link, settings);
                        t.state.lock().unwrap().transfer = Some(tr.clone());
                        *active = Some(tr);
                    } else {
                        let keep = partial_handshake(detection);
                        let n = detection.len() - keep;
                        emit_utf8(t, utf8, &detection[..n]);
                        detection.drain(..n);
                    }
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {}
            Err(e) => return Err(format!("SSH 读取失败：{e}")),
        }
        if eof {
            if !detection.is_empty() {
                emit_utf8(t, utf8, detection);
            }
            if !utf8.is_empty() {
                t.append(utf8);
            }
            return Ok(None);
        }
        Ok(Some(busy))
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
    let name = if port == 22 {
        host.to_owned()
    } else {
        format!("[{host}]:{port}")
    };
    match check_host_record(&known, &name, port, key) {
        CheckResult::Match => Ok(()),
        CheckResult::Mismatch => {
            let fingerprint = ssh.host_key_hash(ssh2::HashType::Sha256)
                .map(|hash| format!("SHA256:{}", STANDARD_NO_PAD.encode(hash)))
                .unwrap_or_else(|| "不可用".into());
            let algorithm = ssh.methods(ssh2::MethodType::HostKey).unwrap_or("未知");
            Err(format!("主机密钥校验失败：收到的密钥与已保存记录不一致，已拒绝连接。\n主机记录：{name}\nknown_hosts：{}\n服务器密钥算法：{algorithm}\n服务器指纹：{fingerprint}\n请通过独立可信渠道核实指纹后再更新记录。", path.display()))
        }
        CheckResult::Failure => Err("主机密钥校验失败".into()),
        CheckResult::NotFound => {
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
            }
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
fn check_host_record(known: &ssh2::KnownHosts, name: &str, port: u16, key: &[u8]) -> CheckResult {
    if port == 22 {
        known.check_port(name, port, key)
    } else {
        // check_port also searches the bare host, which belongs to port 22.
        known.check(name, key)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cancelling_waiter_does_not_interrupt_shared_terminal_command() {
        let manager = SessionManager::new(json!({}));
        let (terminal, writes) = manager.terminal(Value::Null, None, Arc::new(Mutex::new(None)), String::new());
        {
            let mut state = terminal.state.lock().unwrap();
            state.status = "connected".into();
            state.agent = "$ ".into();
            state.last = Instant::now() - Duration::from_secs(1);
        }
        let active_cancel = AtomicBool::new(false);
        let waiting_cancel = AtomicBool::new(false);
        thread::scope(|scope| {
            let active = scope.spawn(|| manager.execute(&terminal.id, "echo active", 10., &active_cancel));
            let Command::Write(script) = writes.recv_timeout(Duration::from_secs(3)).unwrap() else {
                panic!("expected the active command to be queued");
            };
            let script = String::from_utf8(script).unwrap();
            assert!(script.contains("eval 'echo active'"));
            let token = script.lines().last().unwrap()
                .strip_prefix("printf '\\n%s%s %d\\n' __YH S_").unwrap()
                .strip_suffix("_END__ \"$?\"").unwrap();

            let waiting = manager.execute_with_wait_hook(&terminal.id, "echo waiting", 10., &waiting_cancel, || {
                waiting_cancel.store(true, Ordering::SeqCst);
            }).unwrap();
            assert!(waiting_cancel.load(Ordering::SeqCst), "the waiter never hit the held lock");
            assert_eq!(waiting["cancelled"], true);
            assert_eq!(waiting["started"], false);
            assert!(!active.is_finished());
            assert!(matches!(writes.try_recv(), Err(mpsc::TryRecvError::Empty)));

            terminal.append(format!("__YHS_{token}_START__\nactive\n__YHS_{token}_END__ 0\n").as_bytes());
            let result = active.join().unwrap().unwrap();
            assert_eq!(result, json!({"output":"active","exitCode":0,"timedOut":false,"cancelled":false,"started":true}));
            assert!(matches!(writes.try_recv(), Err(mpsc::TryRecvError::Empty)));
        });
    }

    #[test]
    fn known_hosts_records_isolate_custom_ports() {
        let ssh = Session::new().unwrap();
        let mut known = ssh.known_hosts().unwrap();
        let default_key = b"default host key";
        let custom_key = b"custom port host key";
        let kind = ssh2::KnownHostKeyFormat::Ed25519;
        known.add("example.test", default_key, "", kind).unwrap();
        assert!(matches!(check_host_record(&known, "[example.test]:2222", 2222, custom_key), CheckResult::NotFound));
        known.add("[example.test]:2222", custom_key, "", kind).unwrap();
        assert!(matches!(check_host_record(&known, "example.test", 22, default_key), CheckResult::Match));
        assert!(matches!(check_host_record(&known, "[example.test]:2222", 2222, custom_key), CheckResult::Match));
        assert!(matches!(check_host_record(&known, "[example.test]:2222", 2222, default_key), CheckResult::Mismatch));
        assert!(matches!(check_host_record(&known, "example.test", 22, custom_key), CheckResult::Mismatch));
    }
    #[test]
    fn password_prompt_does_not_consume_otp() {
        for prompt in ["Password:", "登录密码：", "口令："] {
            assert!(is_password_prompt(prompt), "{prompt}");
        }
        for prompt in [
            "One-time password:",
            "One time password:",
            "动态密码：",
            "一次性口令：",
            "验证码：",
            "Password token:",
            "Verification password:",
            "Passcode:",
        ] {
            assert!(!is_password_prompt(prompt), "{prompt}");
        }
    }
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
