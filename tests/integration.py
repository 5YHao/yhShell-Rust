"""Real subprocess integration tests for the Rust --stdio-api backend.

Default: all configuration, SSH, streaming AI/approval and history tests.
  D:\\code\\yhShell\\.venv\\Scripts\\python.exe tests/integration.py
  python tests/integration.py --binary path/to/yhshell-rust.exe --config-only

Full tests require paramiko and BusyBox sh (YHS_BUSYBOX or --busybox).
Nothing launches Python from Rust. This is a DEVELOPMENT test runner only.
Every configuration/home/known_hosts/log path belongs to a TemporaryDirectory;
all network services bind 127.0.0.1 on kernel-selected ephemeral ports. No real
provider or SSH server is contacted. Fixtures are imported, never launched with
their fixed default ports or personal host-key locations.
"""
from __future__ import annotations
import argparse
import importlib.util
import json
import os
from pathlib import Path
import queue
import shutil
import socket
import subprocess
import sys
import tempfile
import threading
import time
import traceback
from http.server import ThreadingHTTPServer

HERE = Path(__file__).resolve().parent
ROOT = HERE.parent


def check(condition, message):
    if not condition:
        raise AssertionError(message)


def load_fixture(name):
    spec = importlib.util.spec_from_file_location(name, HERE / f"{name}.py")
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


class Backend:
    TEST_PASSWORD = "yhShell-local-test-密码"

    def __init__(self, binary, home, *, authenticate=True):
        self.home = Path(home)
        self.env = os.environ.copy()
        for key in ("YHSHELL_HOME", "YHSELL_HOME", "HOME", "USERPROFILE", "APPDATA", "LOCALAPPDATA"):
            self.env[key] = str(self.home)
        # Keep dependencies off any externally configured proxy.
        self.env["NO_PROXY"] = self.env["no_proxy"] = "127.0.0.1,localhost"
        self.log = open(self.home / "backend-stderr.log", "a", encoding="utf-8")
        self.process = subprocess.Popen([str(binary), "--stdio-api"], stdin=subprocess.PIPE,
            stdout=subprocess.PIPE, stderr=self.log, text=True, encoding="utf-8", bufsize=1, env=self.env)
        self.lines = queue.Queue()
        def consume():
            for line in self.process.stdout:
                self.lines.put(line)
            self.lines.put(None)
        threading.Thread(target=consume, daemon=True).start()
        if authenticate:
            try:
                self.authenticate()
            except Exception:
                self.close()
                raise

    def authenticate(self):
        status = self.call("auth_status")["status"]
        if status == "setup":
            self.call("auth_setup", self.TEST_PASSWORD, self.TEST_PASSWORD)
        elif status == "locked":
            self.call("auth_unlock", self.TEST_PASSWORD)
        else:
            check(status == "unlocked", f"unexpected authentication status: {status}")

    def call(self, method, *args, ok=True, timeout=45):
        self.process.stdin.write(json.dumps({"method": method, "args": args}, ensure_ascii=False) + "\n")
        self.process.stdin.flush()
        try:
            line = self.lines.get(timeout=timeout)
        except queue.Empty:
            raise AssertionError(f"{method}: backend response timed out ({timeout}s)")
        if line is None:
            code = self.process.wait(timeout=5)
            raise AssertionError(f"{method}: backend exited code={code} (0x{code & 0xffffffff:08x}); inspect {self.home / 'backend-stderr.log'}")
        result = json.loads(line)
        check(isinstance(result, dict), f"{method}: non-object response {result!r}")
        if ok is not None:
            check(result.get("ok") is ok, f"{method}: expected ok={ok}, got {result!r}")
        return result

    def close(self):
        if self.process.poll() is None:
            try:
                self.call("shutdown_sessions", timeout=5)
            except Exception:
                pass
            self.process.stdin.close()
            try:
                self.process.wait(timeout=5)
            except subprocess.TimeoutExpired:
                self.process.kill()
                self.process.wait(timeout=5)
        self.log.close()


def assert_public(state, *secrets):
    payload = json.dumps(state, ensure_ascii=False)
    for secret in secrets:
        check(secret not in payload, f"secret leaked in public response: {secret!r}")
    for host in state.get("hosts", []):
        check("password" not in host and "passphrase" not in host, "host contains raw secret fields")
    for provider in state.get("providers", []):
        check("apiKey" not in provider, "provider contains raw apiKey")


def items(state):
    return [item for group in state["snippets"] for item in group["items"]]


def configuration_tests(b):
    boot = b.call("bootstrap")
    check(Path(boot["configDir"]).resolve() == b.home.resolve(), "YHSHELL_HOME ignored")
    check(len(items(boot)) == 128, "built-in catalogue must have all 128 commands")
    check(not boot["hosts"] and not boot["models"], "fresh home contains personal or seeded models")
    settings = b.call("save_settings", {"fontSize": 100, "commandTimeout": "12", "theme": "invalid",
        "updateAutoCheck": False, "modelSyncHours": 0, "terminalHighlightRules": {"error": False}})["settings"]
    check(settings["fontSize"] == 28 and settings["commandTimeout"] == 12, "setting clamp/coercion failed")
    check(settings["theme"] == "dark" and settings["terminalHighlightRules"]["error"] is False, "setting validation failed")
    b.call("save_host", {"host": "127.0.0.1"}, ok=False)
    host = {"name": "isolated host", "host": "127.0.0.1", "username": "tester", "auth": "password",
        "password": "host-secret-987", "passphrase": "phrase-secret-456", "port": 2222}
    saved = b.call("save_host", host)
    hid = saved["hostId"]
    assert_public(saved, host["password"], host["passphrase"])
    check(saved["hosts"][0]["hasPassword"] and saved["hosts"][0]["hasPassphrase"], "missing secret flags")
    b.call("save_host", {**host, "id": hid, "name": "edited", "password": "", "passphrase": ""})
    check(b.call("reveal_secret", "host-password", hid)["value"] == host["password"], "empty edit wiped password")
    check(b.call("reveal_secret", "host-passphrase", hid)["value"] == host["passphrase"], "empty edit wiped passphrase")
    b.call("save_provider", {"baseUrl": "file:///not-network"}, ok=False)
    # Only localhost endpoints are ever persisted, even during configuration-only tests.
    p = b.call("save_provider", {"name": "local mock", "baseUrl": "http://127.0.0.1:1/v1/",
        "apiKey": "integration-provider-secret", "models": ["alpha", "alpha", "beta"], "temperature": 50, "maxTokens": 1})
    pid = p["providerId"]
    provider = next(x for x in p["providers"] if x["id"] == pid)
    check(provider["models"] == ["alpha", "beta"], "model deduplication failed")
    check(provider["temperature"] == 2 and provider["maxTokens"] == 64, "provider numeric bounds failed")
    assert_public(p, "integration-provider-secret", host["password"], host["passphrase"])
    disk = json.loads((b.home / "config.json").read_text(encoding="utf-8"))
    stored_host = next(x for x in disk["hosts"] if x["id"] == hid)
    stored_provider = next(x for x in disk["providers"] if x["id"] == pid)
    for token in (stored_host["password"], stored_host["passphrase"], stored_provider["apiKey"]):
        check(token.startswith("dpapi:" if os.name == "nt" else "b64:"), "new secret lacks protected storage prefix")
    disk_text = json.dumps(disk)
    check(all(secret not in disk_text for secret in (host["password"], host["passphrase"], "integration-provider-secret")), "live stored secret is plaintext")
    b.call("set_active_model", f"{pid}::beta")
    check(b.call("bootstrap")["activeModelId"] == f"{pid}::beta", "active model not selected")
    fallback = b.call("set_provider_models", pid, ["alpha"])
    check(fallback["activeModelId"] == f"{pid}::alpha", "removed active model did not fall back")
    b.call("save_provider", {"id": pid, "baseUrl": "http://127.0.0.1:1/v1", "clearKey": True})
    check(b.call("reveal_secret", "provider", pid)["value"] == "", "clearKey ignored")
    a = b.call("snippet_save_group", {"name": "group A"})["groupId"]
    c = b.call("snippet_save_group", {"name": "group B"})["groupId"]
    sid = b.call("snippet_save", {"groupId": a, "command": "echo <内容>", "name": "custom"})["id"]
    moved = b.call("snippet_save", {"id": sid, "groupId": c, "command": "printf '<内容>'"})
    check(sum(x["id"] == sid for x in items(moved)) == 1, "cross-group move duplicated snippet")
    check(next(x for x in items(moved) if x["id"] == sid)["variables"] == ["内容"], "variables missing")
    patched = b.call("snippet_save", {"builtin": True, "id": "k8s-nodes", "command": "kubectl get nodes", "note": ""})
    check(next(x for x in items(patched) if x["id"] == "k8s-nodes")["edited"], "builtin override ignored")
    hidden = b.call("snippet_delete", {"builtin": True, "id": "k8s-nodes"})
    check(not any(x["id"] == "k8s-nodes" for x in items(hidden)), "builtin not hidden")
    reset = b.call("snippet_reset")
    check(len(items(reset)) == 129 and any(x["id"] == sid for x in items(reset)), "reset removed custom snippets")
    b.call("snippet_delete", {"id": sid})
    b.call("snippet_delete_group", {"groupId": a})
    b.call("snippet_delete_group", {"groupId": c})
    check(len(items(b.call("bootstrap"))) == 128, "custom snippet deletion failed")
    # Seed a developer-owned archive record to test restart repair without live AI.
    record_id = "a123456789abcdef"
    record = {"id": record_id, "title": "中断归档", "host": "127.0.0.1", "username": "tester", "port": 2222,
        "messages": [{"role": "user", "content": "开发集成测试"}, {"role": "assistant", "content": "",
        "tool_calls": [{"id": "unfinished", "function": {"name": "run_command", "arguments": "{}"}}]}],
        "toolMeta": {"unfinished": {"command": "echo test"}}}
    archive = b.home / "conversations"
    archive.mkdir(exist_ok=True)
    (archive / f"{record_id}.json").write_text(json.dumps(record, ensure_ascii=False), encoding="utf-8")
    listing = b.call("conversation_list")["conversations"]
    check(any(x["id"] == record_id and x["messageCount"] == 2 for x in listing), "archive summary missing")
    entries = b.call("conversation_get", record_id)["entries"]
    check(entries[-1]["role"] == "tool" and entries[-1]["status"] == "skipped", "interrupted tool not repaired")
    exported = Path(b.call("conversation_export", record_id)["path"])
    check(exported.parent.resolve() == archive.resolve(), "export escaped archive")
    check("开发集成测试" in exported.read_text(encoding="utf-8"), "export lost user text")
    b.call("conversation_get", "../../config", ok=False)
    check(b.call("conversation_delete", record_id)["deleted"], "archive delete failed")
    b.call("conversation_get", record_id, ok=False)
    check(not b.call("conversation_delete", "../../config")["deleted"], "path traversal deletion accepted")
    check(b.call("delete_host", hid)["hosts"] == [], "host delete failed")
    deleted = b.call("delete_provider", pid)
    check(not any(x["id"] == pid for x in deleted["providers"]), "provider delete failed")
    on_disk = (b.home / "config.json").read_text(encoding="utf-8")
    check("host-secret-987" not in on_disk and "integration-provider-secret" not in on_disk, "secret plaintext persisted")
    print("PASS configuration, validation, secrets, snippets, history")


class LocalServices:
    def __init__(self, home, busybox):
        self.home = Path(home)
        self.busybox = busybox
        self.transports = []
        self.channel_threads = []
        self.stop = threading.Event()

    def __enter__(self):
        import paramiko
        ssh = load_fixture("fake_sshd")
        ssh.BUSYBOX = str(self.busybox)
        # Avoid ensure_host_key() and its on-disk default key. Generate a temporary
        # in-memory key, and never call fixture.make_sandbox() outside our home.
        sandbox = self.home / "remote"
        sandbox.mkdir()
        for name, content in ssh.SANDBOX_FILES.items():
            target = sandbox / name
            target.parent.mkdir(parents=True, exist_ok=True)
            target.write_text(content, encoding="utf-8")
        key = paramiko.RSAKey.generate(2048)
        self.socket = socket.socket()
        self.socket.bind(("127.0.0.1", 0))
        self.socket.listen(8)
        self.socket.settimeout(0.2)
        self.ssh_port = self.socket.getsockname()[1]
        def connection(client):
            # Old system libssh2 builds mishandle Paramiko's group-exchange
            # negotiation. Pin the fixture to mutually supported curve25519/ECDH
            # and fixed DH groups; this changes only the test server algorithms.
            transport = paramiko.Transport(client)
            security = transport.get_security_options()
            security.kex = tuple(k for k in security.kex if "group-exchange" not in k)
            self.transports.append(transport)
            transport.add_server_key(key)
            try:
                transport.start_server(server=ssh.Server())
                while transport.is_active() and not self.stop.is_set():
                    channel = transport.accept(0.2)
                    if channel:
                        worker = threading.Thread(target=ssh.serve_channel, args=(channel, str(sandbox)), daemon=True)
                        self.channel_threads.append(worker)
                        worker.start()
            except (EOFError, OSError, paramiko.SSHException):
                pass
            finally:
                transport.close()
        def accept():
            while not self.stop.is_set():
                try:
                    client, _ = self.socket.accept()
                except socket.timeout:
                    continue
                except OSError:
                    return
                threading.Thread(target=connection, args=(client,), daemon=True).start()
        threading.Thread(target=accept, daemon=True).start()
        llm = load_fixture("fake_llm")
        self.http = ThreadingHTTPServer(("127.0.0.1", 0), llm.Handler)
        self.http.blocked_model_requests = queue.Queue()
        self.http.release_blocked_model = threading.Event()
        self.http.review_requests = queue.Queue()
        self.http.review_responses = queue.Queue()
        self.llm_port = self.http.server_address[1]
        threading.Thread(target=self.http.serve_forever, daemon=True).start()
        return self

    def __exit__(self, *exc):
        self.stop.set()
        self.http.release_blocked_model.set()
        self.socket.close()
        for transport in self.transports:
            transport.close()
        self.http.shutdown()
        self.http.server_close()
        # Channel pumps close BusyBox stdin when the transport closes. Wait for
        # fixture finally blocks to reap their subprocesses before deleting home.
        for worker in self.channel_threads:
            worker.join(timeout=5)


def wait_for(b, predicate, description, timeout=30):
    deadline = time.monotonic() + timeout
    last = None
    while time.monotonic() < deadline:
        last = b.call("poll")
        result = predicate(last)
        if result:
            return result
        time.sleep(0.05)
    raise AssertionError(f"timeout waiting for {description}; last poll={last!r}")


def model_catalogue_tests(b, services):
    b.call("save_settings", {"modelSyncHours": 0})
    saved = b.call("save_provider", {"name": "empty local provider", "baseUrl": f"http://127.0.0.1:{services.llm_port}/v1"})
    provider_id = saved["providerId"]
    def lookup(state):
        return next(x for x in state["providers"] if x["id"] == provider_id)
    check(not lookup(saved)["models"], "saving an empty provider enabled models")
    wait_for(b, lambda p: any(e["type"] == "models_changed" for e in p["events"]),
        "background catalogue fetch after saving with scheduled sync disabled", timeout=10)
    state = b.call("bootstrap")
    check(lookup(state)["modelOptions"] == ["mock-agent", "mock-extra"], "background fetch did not populate candidates")
    check(not lookup(state)["models"] and not state["activeModelId"], "background fetch enabled a candidate")
    check(lookup(state)["lastSync"] > 0, "background fetch did not record its sync time")

    state = b.call("set_provider_models", provider_id, ["local-manual"], ["stale-option"])
    check(state["activeModelId"] == f"{provider_id}::local-manual", "manual selection was not applied")
    refreshed = b.call("sync_all_models")
    check(lookup(refreshed)["modelOptions"] == ["mock-agent", "mock-extra", "local-manual"], "forced sync did not refresh candidates")
    check(lookup(refreshed)["models"] == ["local-manual"], "forced sync changed enabled models")
    check(refreshed["activeModelId"] == state["activeModelId"], "forced sync changed the active model")
    b.call("delete_provider", provider_id)
    print("PASS background provider catalogue fetch and forced sync preserve manual model selection")


def ssh_ai_tests(b, services):
    model_catalogue_tests(b, services)
    provider = b.call("save_provider", {"name": "local streaming fixture", "baseUrl": f"http://127.0.0.1:{services.llm_port}/v1",
        "apiKey": "local-only-secret", "models": ["mock-agent"]})
    model_id = f"{provider['providerId']}::mock-agent"
    b.call("set_active_model", model_id)
    fetched = b.call("fetch_provider_models", {"providerId": provider["providerId"]})
    check(fetched["models"] == ["mock-agent", "mock-extra"], "HTTP /models catalogue mismatch")
    check("pong" in b.call("test_model", model_id)["message"], "non-streaming ping did not reach mock")
    b.call("save_settings", {"agentApproval": "confirm", "commandTimeout": 15, "maxAgentSteps": 4})
    saved = b.call("save_host", {"name": "ephemeral SSH", "host": "127.0.0.1", "port": services.ssh_port,
        "username": "tester", "auth": "password", "password": "test"})
    sid = b.call("connect", {"hostId": saved["hostId"], "cols": 100, "rows": 30})["session"]["id"]
    def connected(p):
        session = next((x for x in p["sessions"] if x["id"] == sid), None)
        check(not session or session["status"] != "error", f"SSH failed: {session!r}")
        return session and session["status"] == "connected"
    wait_for(b, connected, "SSH password authentication")
    check((b.home / ".ssh" / "known_hosts").exists(), "isolated host trust file not created")
    b.call("ssh_resize", sid, 120, 36)
    b.call("ssh_write", sid, "")
    b.call("ssh_write", sid, "printf 'INTEGRATION_%s\\n' 'TERMINAL_OK'\r")
    output = []
    def terminal(p):
        output.append(p.get("output", {}).get(sid, ""))
        return "INTEGRATION_TERMINAL_OK" in "".join(output)
    wait_for(b, terminal, "real terminal execution")
    # One terminal can host several parallel chats; duplicating it creates another terminal.
    chat = b.call("agent_create", sid)["chatId"]
    second = b.call("agent_create", sid)["chatId"]
    check(chat != second, "agent_create reused the same chat for one terminal")
    other_sid = b.call("duplicate_session", sid)["session"]["id"]
    other = b.call("agent_create", other_sid)["chatId"]
    check(other != chat and other != second, "duplicated terminal did not get an independent chat")
    wait_for(b, lambda p: any(x["id"] == other_sid and x["status"] == "connected" for x in p["sessions"]), "duplicated SSH session")
    b.call("agent_send", chat, "请检查磁盘与内存")
    events = []
    def pending(p):
        events.extend(p["events"])
        errors = [e for e in p["events"] if e.get("type") == "error"]
        check(not errors, f"agent error: {errors!r}")
        for e in p["events"]:
            if e.get("session") == chat and e.get("type") == "tool" and e.get("call", {}).get("status") == "pending":
                return e["call"]
        return None
    call = wait_for(b, pending, "streamed tool approval", timeout=45)
    check(call["command"] == "df -h && free -m", "streamed tool arguments wrong")
    check(b.call("agent_history", other)["messages"] == [], "chat isolation failed")
    check(b.call("agent_history", second)["messages"] == [], "parallel chat on the same terminal leaked messages")
    b.call("agent_resolve", other, call["callId"], "run", "", ok=False)
    b.call("agent_resolve", second, call["callId"], "run", "", ok=False)
    b.call("agent_resolve", chat, call["callId"], "run", "")
    def finished(p):
        events.extend(p["events"])
        check(not [e for e in p["events"] if e.get("type") == "error"], f"agent error: {p['events']!r}")
        state = b.call("agent_history", chat)
        return not state["busy"] and any(e.get("role") == "assistant" and "健康范围" in e.get("text", "") for e in state["messages"])
    wait_for(b, finished, "SSH tool execution and final SSE answer", timeout=60)
    history = b.call("agent_history", chat)["messages"]
    tools = [e for e in history if e["role"] == "tool"]
    check(tools and tools[-1]["status"] == "done" and tools[-1]["exitCode"] == 0, f"tool did not succeed: {tools!r}")
    check("Mem" in tools[-1]["output"] or "total" in tools[-1]["output"], "tool output was not real BusyBox output")
    check(any(e["role"] == "assistant" and "健康范围" in e["text"] for e in history), "final SSE text absent")
    check(any(e.get("type") == "delta" for e in events), "no streaming delta event emitted")
    records = b.call("conversation_list")["conversations"]
    record = next((r for r in records if r.get("title") == "请检查磁盘与内存"), None)
    check(record is not None, "live AI conversation not archived")
    persisted = b.call("conversation_get", record["id"])
    check(any(e["role"] == "tool" and e["status"] == "done" for e in persisted["entries"]), "archived tool result missing")
    b.call("agent_load", other, record["id"])
    check(b.call("agent_history", other)["messages"] == persisted["entries"], "history resume changed entries")
    b.call("agent_clear", other)
    check(b.call("agent_history", other)["messages"] == [], "agent clear failed")
    export = Path(b.call("conversation_export", record["id"])["path"])
    check("df -h && free -m" in export.read_text(encoding="utf-8"), "live markdown export missing command")
    b.call("conversation_delete", record["id"])
    agent_interruption_tests(b, services, sid)
    b.call("close_session", sid)
    check(not any(s["id"] == sid for s in b.call("poll")["sessions"]), "closed session retained")
    b.call("agent_create", sid, ok=False)
    b.call("agent_send", chat, "旧会话", ok=False)
    b.call("agent_resolve", chat, call["callId"], "run", "", ok=False)
    b.call("agent_history", other)
    b.call("close_session", other_sid)
    assert_public(b.call("bootstrap"), "local-only-secret")
    print("PASS localhost SSH terminal, HTTP models/ping, SSE approval/tool roundtrip, isolated chats, archive/resume")


def agent_interruption_tests(b, services, sid):
    http = services.http
    chat = b.call("agent_create", sid)["chatId"]
    def history():
        return b.call("agent_history", chat)
    def pending_tool(_poll):
        state = history()
        return not state["busy"] and next((entry for entry in state["messages"]
            if entry["role"] == "tool" and entry["status"] == "pending"), None)
    for explicit_stop in (True, False):
        b.call("agent_send", chat, "integration:blocked")
        http.blocked_model_requests.get(timeout=10)
        if explicit_stop:
            b.call("agent_cancel", chat)
            check(not history()["busy"], "stopping did not settle the blocked turn")
        b.call("agent_send", chat, "integration:replacement")
        wait_for(b, pending_tool, "new reply while the old request is still blocked", timeout=8)
        b.call("agent_cancel", chat)
        check(any(e.get("status") == "skipped" for e in history()["messages"]), "pending command was not settled")
        b.call("agent_clear", chat)
    http.release_blocked_model.set()

    b.call("save_settings", {"agentApproval": "safe"})
    for response, expected in (
        ("not safe", "pending"),
        ('{"safe":"true"}', "pending"),
        ('{"safe":false,"reason":"需人工确认"}', "pending"),
        ('{"safe":true,"reason":"只读"}', "done"),
    ):
        http.review_responses.put(response)
        b.call("agent_send", chat, "integration:review")
        review = http.review_requests.get(timeout=10)
        check(not review.get("stream") and "tools" not in review and len(review["messages"]) == 2,
            "safety review included chat context or tools")
        check(json.loads(review["messages"][1]["content"]) == {"command": "df -h && free -m"},
            "safety review did not receive only the exact command")
        def reviewed(_poll):
            state = history()
            return not state["busy"] and any(e["role"] == "tool" and e["status"] == expected for e in state["messages"])
        wait_for(b, reviewed, f"safety review result {expected}", timeout=10)
        b.call("agent_clear", chat)
    print("PASS stopping and replacing blocked replies, settling pending commands, independent safety review")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary", type=Path, default=ROOT / "target/debug/yhshell-rust.exe")
    parser.add_argument("--busybox", type=Path, default=Path(os.environ.get("YHS_BUSYBOX", str(Path(tempfile.gettempdir()) / "busybox64.exe"))))
    parser.add_argument("--config-only", action="store_true", help="skip SSH/AI; standard-library-only tests")
    parser.add_argument("--keep", action="store_true", help="keep isolated test home and logs after failure")
    options = parser.parse_args()
    check(options.binary.is_file(), f"binary not built: {options.binary}")
    if not options.config_only:
        check(options.busybox.is_file(), f"BusyBox missing: {options.busybox}; use --busybox or YHS_BUSYBOX")
        try:
            import paramiko  # noqa: F401
        except ImportError:
            raise SystemExit("Full tests require paramiko; use original project's .venv Python or --config-only")
    home = Path(tempfile.mkdtemp(prefix="yhshell-rust-integration-"))
    backend = None
    try:
        backend = Backend(options.binary.resolve(), home, authenticate=False)
        check(backend.call("auth_status")["status"] == "setup", "fresh home did not require setup")
        backend.call("bootstrap", ok=False)
        backend.call("auth_setup", "short", "short", ok=False)
        backend.call("auth_setup", Backend.TEST_PASSWORD, "different", ok=False)
        backend.authenticate()
        record = home / "app-password.phc"
        stored = record.read_text(encoding="utf-8")
        check(stored.startswith("$argon2id$") and Backend.TEST_PASSWORD not in stored, "password not securely stored")
        configuration_tests(backend)
        # Restart is a real new process; assert persisted settings and fresh user state.
        backend.close()
        backend = Backend(options.binary.resolve(), home, authenticate=False)
        check(backend.call("auth_status")["status"] == "locked", "restart did not lock the app")
        backend.call("bootstrap", ok=False)
        backend.call("poll", ok=False)
        backend.call("auth_setup", "another-password", "another-password", ok=False)
        backend.call("auth_unlock", "incorrect-password", ok=False)
        backend.call("bootstrap", ok=False)
        time.sleep(1.05)
        backend.authenticate()
        boot = backend.call("bootstrap")
        check(boot["settings"]["fontSize"] == 28 and not boot["hosts"], "restart persistence failed")
        if not options.config_only:
            with LocalServices(home, options.busybox.resolve()) as services:
                ssh_ai_tests(backend, services)
        backend.close()
        record.write_text("invalid password record", encoding="utf-8")
        backend = Backend(options.binary.resolve(), home, authenticate=False)
        backend.call("auth_status", ok=False)
        backend.call("auth_setup", Backend.TEST_PASSWORD, Backend.TEST_PASSWORD, ok=False)
        backend.call("auth_unlock", Backend.TEST_PASSWORD, ok=False)
        backend.call("bootstrap", ok=False)
        check(record.read_text(encoding="utf-8") == "invalid password record", "corrupt record was replaced")
        print("PASS application password setup, restart, unlock and corrupt-record protection")
        print("ALL INTEGRATION ASSERTIONS PASSED")
        return 0
    except Exception:
        traceback.print_exc()
        if (home / "backend-stderr.log").exists():
            print((home / "backend-stderr.log").read_text(encoding="utf-8", errors="replace"), file=sys.stderr)
        return 1
    finally:
        if backend:
            backend.close()
        if options.keep:
            print(f"Isolated test artifacts: {home}")
        else:
            shutil.rmtree(home)


if __name__ == "__main__":
    raise SystemExit(main())
