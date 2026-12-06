"""Usage: forge_stub.py DATA_DIR STATE_DIR. The stub forge and registry of the project:maintenance:inspect proof (case input, an outside
service): GitHub's REST API on 127.0.0.1:18080, Packagist on 127.0.0.1:18081 and npm on 127.0.0.1:18082, inside the nested Gateway.

It serves the fixture repository of DATA_DIR/repository.json at the head named in STATE_DIR/state.json (`{"head": "a", "releases":
"p2"}`), and the Packagist answers of DATA_DIR/packagist.json. It checks the App JWT (RS256) against STATE_DIR/app.pem with openssl,
mints repository tokens, and answers repository calls only with a token it minted. Every request is one JSON line in
STATE_DIR/requests.log: the method, the path and the credential it carried (`jwt`, `token` or `none`). No secret is logged."""
import hashlib
import http.server
import json
import os
import select
import socketserver
import subprocess
import sys
import tempfile
import threading
import time
import urllib.parse
from base64 import urlsafe_b64decode

DATA, STATE = sys.argv[1], sys.argv[2]
APP_ID = '4242'
INSTALLATION = 7
LOCK = threading.Lock()
# Each minted token and the permissions it was asked for: other Gateway clients (the CI runner collector) also read GitHub through
# the App, and the log names the scope of each token request so a case counts only the inspection's.
TOKENS = {}


def load(name):
    with open(os.path.join(DATA, name)) as stream:
        return json.load(stream)


REPOSITORY = load('repository.json')
PACKAGIST = load('packagist.json')


def state():
    try:
        with open(os.path.join(STATE, 'state.json')) as stream:
            return {'head': 'a', 'releases': 'p2', **json.load(stream)}
    except (OSError, ValueError):
        return {'head': 'a', 'releases': 'p2'}


def observe_input():
    path = os.path.join(STATE, 'observe-pull.json')
    try:
        with open(path) as stream:
            return json.load(stream)
    except FileNotFoundError:
        return {}


def observe_gate(settings, route):
    """Hold only the named fixture read, so a case can change live state before settlement."""
    if settings.get('hold') != route:
        return
    gate = os.path.join(STATE, 'observe-gate')
    release = os.open(gate + '.release', os.O_RDWR | os.O_NONBLOCK)
    try:
        with open(gate + '.entered', 'w'):
            pass
        ready, _, _ = select.select([release], [], [], 55)
        if ready:
            os.read(release, 1)
    finally:
        os.close(release)


def blob_sha(content):
    data = content.encode()
    return hashlib.sha1(b'blob %d\0' % len(data) + data).hexdigest()


def b64(text):
    return urlsafe_b64decode(text + '=' * (-len(text) % 4))


def jwt_valid(token):
    """An RS256 JWT of App 4242, signed with the key whose public half the fixture wrote, and not expired."""
    try:
        header, payload, signature = token.split('.')
        claims = json.loads(b64(payload))
        if json.loads(b64(header)).get('alg') != 'RS256' or str(claims.get('iss')) != APP_ID or claims.get('exp', 0) < time.time():
            return False
        with tempfile.TemporaryDirectory() as folder:
            data, sig = os.path.join(folder, 'data'), os.path.join(folder, 'sig')
            with open(data, 'wb') as stream:
                stream.write(f'{header}.{payload}'.encode())
            with open(sig, 'wb') as stream:
                stream.write(b64(signature))
            done = subprocess.run(['openssl', 'dgst', '-sha256', '-verify', os.path.join(STATE, 'app.pem'), '-signature', sig, data],
                                  capture_output=True)
            return done.returncode == 0
    except (ValueError, OSError):
        return False


class Handler(http.server.BaseHTTPRequestHandler):
    role = 'github'

    def log_message(self, *args):
        pass

    def credential(self):
        value = self.headers.get('Authorization') or ''
        if not value.startswith('Bearer '):
            return 'none', None
        token = value[7:]
        if token in TOKENS:
            return 'token', token
        return ('jwt', token) if jwt_valid(token) else ('invalid', None)

    def note(self, credential, scope=None):
        with LOCK, open(os.path.join(STATE, 'requests.log'), 'a') as stream:
            stream.write(json.dumps({'service': self.role, 'method': self.command, 'path': self.path, 'credential': credential,
                                     'scope': scope}) + '\n')

    def answer(self, status, body, kind='application/json'):
        data = body if isinstance(body, bytes) else json.dumps(body).encode()
        self.send_response(status)
        self.send_header('Content-Type', kind)
        self.send_header('Content-Length', str(len(data)))
        self.end_headers()
        self.wfile.write(data)

    def do_GET(self):
        self.route()

    def do_POST(self):
        self.route()

    def route(self):
        credential, token = self.credential()
        length = int(self.headers.get('Content-Length') or 0)
        body = self.rfile.read(length) if length else b''
        # The scope of the token a request uses, or that a token request asks for.
        scope = TOKENS.get(token) if credential == 'token' else None
        if self.path.endswith('/access_tokens') and self.command == 'POST':
            try:
                scope = ','.join(sorted(json.loads(body or b'{}').get('permissions', {})))
            except ValueError:
                scope = None
        self.note(credential, scope)
        parsed = urllib.parse.urlsplit(self.path)
        getattr(self, self.role)(parsed, credential, body, scope)

    def github(self, parsed, credential, body, scope):
        repository = REPOSITORY['repository']
        base = f'/repos/{repository}'
        head = REPOSITORY['heads'][state()['head']]
        path = parsed.path
        if path == f'{base}/installation':
            return self.answer(200, {'id': INSTALLATION}) if credential == 'jwt' else self.answer(401, {'message': 'Bad credentials'})
        if path == f'/app/installations/{INSTALLATION}/access_tokens' and self.command == 'POST':
            if credential != 'jwt':
                return self.answer(401, {'message': 'Bad credentials'})
            request = json.loads(body or b'{}')
            if request.get('repositories') != [repository.split('/')[1]]:
                return self.answer(422, {'message': 'Repository not in installation'})
            settings = observe_input()
            if settings.get('state') == 'token-unavailable' and scope == 'contents,pull_requests':
                observe_gate(settings, 'mint')
                return self.answer(403, {'message': 'Fixture installation refused the token'})
            token = f'stub-token-{len(TOKENS) + 1}'
            TOKENS[token] = ','.join(sorted(request.get('permissions', {})))
            expires = time.strftime('%Y-%m-%dT%H:%M:%SZ', time.gmtime(time.time() + 3600))
            permissions = {**request.get('permissions', {}), 'metadata': 'read'}
            return self.answer(201, {'token': token, 'expires_at': expires, 'permissions': permissions})
        if path == '/installation/repositories':
            return self.answer(200, {'total_count': 1, 'repositories': [{'full_name': repository}]})
        if not path.startswith(base + '/') or credential != 'token':
            return self.answer(404 if credential == 'token' else 401, {'message': 'Not Found'})
        rest = path[len(base) + 1:]
        if rest == f"commits/{REPOSITORY['branch']}":
            observe_gate(observe_input(), 'commit')
            return self.answer(200, head['commit'].encode(), 'application/vnd.github.sha')
        if rest == f"git/trees/{head['commit']}":
            entries = [{'path': name, 'mode': '100644', 'type': 'blob', 'sha': blob_sha(text)} for name, text in sorted(head['files'].items())]
            return self.answer(200, {'sha': 'c' * 40, 'truncated': False, 'tree': entries})
        if rest == 'pulls/42':
            settings = observe_input()
            if settings.get('state') is None or 'pull_requests' not in (scope or '').split(','):
                return self.answer(404, {'message': 'Not Found'})
            observe_gate(settings, 'pull')
            pull_state = settings['state']
            if pull_state == 'unavailable':
                return self.answer(503, {'message': 'Fixture forge unavailable'})
            return self.answer(200, {
                'number': 42, 'html_url': f'https://github.com/{repository}/pull/42',
                'state': 'open' if pull_state == 'open' else 'closed', 'merged': pull_state == 'merged',
                'head': {'sha': 'd' * 40},
            })
        if rest.startswith('git/blobs/'):
            wanted = rest[len('git/blobs/'):]
            for files in (heads['files'] for heads in REPOSITORY['heads'].values()):
                for text in files.values():
                    if blob_sha(text) == wanted:
                        return self.answer(200, text.encode(), 'application/vnd.github.raw+json')
        return self.answer(404, {'message': 'Not Found'})

    def packagist(self, parsed, credential, body, scope):
        releases = PACKAGIST[state()['releases']]
        if parsed.path.startswith('/p2/') and parsed.path.endswith('.json'):
            name = parsed.path[4:-5]
            rows = releases.get(name)
            return self.answer(200, {'packages': {name: rows}, 'minified': 'composer/2.0'}) if rows else self.answer(404, {})
        if parsed.path == '/api/security-advisories/':
            names = urllib.parse.parse_qs(parsed.query).get('packages[]', [])
            return self.answer(200, {'advisories': {name: PACKAGIST['advisories'][name] for name in names if name in PACKAGIST['advisories']}})
        return self.answer(404, {})

    def npm(self, parsed, credential, body, scope):
        return self.answer(404, {'error': 'Not found'})


class Server(socketserver.ThreadingMixIn, http.server.HTTPServer):
    daemon_threads = True
    allow_reuse_address = True


def serve(role, port):
    handler = type(f'{role}Handler', (Handler,), {'role': role})
    Server(('127.0.0.1', port), handler).serve_forever()


if __name__ == '__main__':
    for role, port in (('packagist', 18081), ('npm', 18082)):
        threading.Thread(target=serve, args=(role, port), daemon=True).start()
    serve('github', 18080)
