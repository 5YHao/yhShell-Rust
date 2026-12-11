"""Local-only real SSH regression: modern KEX, partial auth, interactive auth and cancel."""
import argparse
from pathlib import Path
import socket
import tempfile
import threading

import paramiko
from integration import Backend, check, wait_for


class Server(paramiko.ServerInterface):
    def __init__(self):
        self.password_ok = False
        self.round = 0

    def get_allowed_auths(self, username):
        if username in ('interactive', 'interactive-only') or self.password_ok:
            return 'keyboard-interactive'
        return 'password'

    def check_auth_password(self, username, password):
        if username == 'interactive-only':
            self.round = -1
        elif username == 'password-only' and password == ' 密码 ':
            return paramiko.AUTH_SUCCESSFUL
        elif username == 'partial' and password == 'local-password':
            self.password_ok = True
            return paramiko.AUTH_PARTIALLY_SUCCESSFUL
        return paramiko.AUTH_FAILED

    def check_auth_interactive(self, username, submethods):
        if username == 'interactive-only' and self.round == 0:
            self.round = 3
            return paramiko.InteractiveQuery('Login', '', ('Password:', False))
        if username == 'interactive':
            self.round = 1
            return paramiko.InteractiveQuery('Login', '', ('Password:', False))
        if self.password_ok:
            self.round = 2
            return paramiko.InteractiveQuery('MFA', '', ('One-time password:', False))
        return paramiko.AUTH_FAILED

    def check_auth_interactive_response(self, responses):
        if self.round == 3 and responses == ['local-password']:
            return paramiko.AUTH_SUCCESSFUL
        if self.round == 1 and responses == ['local-password']:
            self.round = 2
            return paramiko.InteractiveQuery('MFA', '', ('动态密码:', False))
        if self.round == 2 and responses == ['123456']:
            return paramiko.AUTH_SUCCESSFUL
        return paramiko.AUTH_FAILED

    def check_channel_request(self, kind, chanid):
        return paramiko.OPEN_SUCCEEDED if kind == 'session' else paramiko.OPEN_FAILED_ADMINISTRATIVELY_PROHIBITED

    def check_channel_pty_request(self, *args):
        return True

    def check_channel_shell_request(self, channel):
        def echo():
            try:
                while data := channel.recv(32768):
                    channel.sendall(f'{channel.chanid}:'.encode() + data)
            except (EOFError, OSError):
                pass
            finally:
                channel.close()

        threading.Thread(target=echo, daemon=True).start()
        return True


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument('--binary', type=Path, default=Path(__file__).resolve().parents[1] / 'target/debug/yhshell-rust.exe')
    options = parser.parse_args()
    with tempfile.TemporaryDirectory(prefix='yhs-mfa-') as home:
        backend = Backend(options.binary.resolve(), home)
        listener = socket.socket()
        listener.bind(('127.0.0.1', 0))
        listener.listen(8)
        listener.settimeout(0.2)
        stop = threading.Event()
        transports = []
        key = paramiko.ECDSAKey.generate()

        def connection(client):
            transport = paramiko.Transport(client)
            transports.append(transport)
            transport.get_security_options().kex = ('curve25519-sha256@libssh.org',)
            transport.add_server_key(key)
            try:
                transport.start_server(server=Server())
                channels = []
                while transport.is_active() and not stop.is_set():
                    channel = transport.accept(0.2)
                    if channel is not None:
                        channels.append(channel)
            except (EOFError, OSError, paramiko.SSHException):
                pass
            finally:
                transport.close()

        def accept():
            while not stop.is_set():
                try:
                    client, _ = listener.accept()
                except socket.timeout:
                    continue
                except OSError:
                    return
                threading.Thread(target=connection, args=(client,), daemon=True).start()

        threading.Thread(target=accept, daemon=True).start()
        try:
            endpoint = {'host': '127.0.0.1', 'port': listener.getsockname()[1]}
            for username, password in [('password-only', ' 密码 '), ('interactive-only', 'local-password')]:
                profile = dict(endpoint, username=username, auth='password', password=password)
                backend.call('test_ssh_connection', profile)
                rejected = backend.call('test_ssh_connection', dict(profile, password='wrong'), ok=False)
                check(not rejected.get('requiresInteraction'), 'incorrect password reported as a pending challenge')

            profile = dict(endpoint, username='password-only', auth='password', password='old')
            saved = backend.call('connect', {'profile': profile, 'save': True})
            failed = saved['session']
            host_id = next(h['id'] for h in saved['hosts'] if h['username'] == profile['username'])

            def session_status(poll, sid, expected):
                return any(s['id'] == sid and s['status'] == expected for s in poll['sessions'])

            wait_for(backend, lambda p: session_status(p, failed['id'], 'error'), 'old password rejected')
            backend.call('save_host', dict(profile, id=host_id, password=' 密码 '))
            backend.call('reconnect_session', failed['id'])
            wait_for(backend, lambda p: session_status(p, failed['id'], 'connected'), 'retry with saved replacement')
            backend.call('close_session', failed['id'])

            for username, cancel in [('partial', False), ('interactive', False), ('partial', True)]:
                profile = {'host': '127.0.0.1', 'port': listener.getsockname()[1],
                           'username': username, 'auth': 'password_mfa', 'password': 'local-password'}
                if not cancel:
                    test = backend.call('test_ssh_connection', profile, ok=False)
                    check(test.get('requiresInteraction'), 'MFA should be reported as requiring interaction')
                sid = backend.call('connect', {'profile': profile})['session']['id']

                def session(poll):
                    return next(s for s in poll['sessions'] if s['id'] == sid)

                def challenge(poll):
                    state = session(poll)
                    check(state['status'] != 'error', f'SSH failed before MFA: {state}')
                    return state.get('authChallenge')

                prompt = wait_for(backend, challenge, 'MFA prompt')
                check(len(prompt['prompts']) == 1, 'expected OTP-only prompt')
                check('Password:' not in prompt['prompts'][0]['text'], 'login password was not automatically supplied')
                backend.call('ssh_auth_respond', sid, prompt['id'], None if cancel else ['123456'])
                expected = 'error' if cancel else 'connected'
                wait_for(backend, lambda p: session(p)['status'] == expected, expected)
                print(f'PASS curve25519/ECDSA + {username} MFA cancel={cancel}')
                if cancel:
                    continue

                connection_count = len(transports)

                def duplicate(source):
                    copy = backend.call('duplicate_session', source, 100, 30)['session']['id']
                    check(copy != source, 'copy must have a unique session ID')

                    def connected(poll):
                        state = next(s for s in poll['sessions'] if s['id'] == copy)
                        check(not state.get('authChallenge'), 'copy requested MFA again')
                        check(state['status'] != 'error', f'copy failed: {state}')
                        return state['status'] == 'connected'

                    wait_for(backend, connected, 'copy to connect', timeout=8)
                    check(len(transports) == connection_count, 'copy opened another SSH transport')
                    return copy

                def assert_echo(session_id, channel_id, token):
                    backend.call('ssh_write', session_id, token)

                    def echoed(poll):
                        outputs = poll['output']
                        check(not any(token in out for other, out in outputs.items() if other != session_id),
                              'terminal output leaked to another session')
                        return f'{channel_id}:{token}' in outputs.get(session_id, '')

                    wait_for(backend, echoed, f'echo on channel {channel_id}', timeout=5)

                copied = duplicate(sid)
                assert_echo(sid, 0, 'source-output')
                assert_echo(copied, 1, 'copy-output')
                backend.call('close_session', sid)
                assert_echo(copied, 1, 'copy-after-source-close')
                second = duplicate(copied)
                assert_echo(second, 2, 'copy-of-copy')
                backend.call('close_session', second)
                assert_echo(copied, 1, 'copy-after-second-close')
                backend.call('close_session', copied)
                backend.call('duplicate_session', copied, ok=False)
                print(f'PASS {username} MFA copies share transport with independent channels')
        finally:
            stop.set()
            listener.close()
            for transport in transports:
                transport.close()
            backend.close()


if __name__ == '__main__':
    main()
