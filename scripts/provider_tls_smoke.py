"""Local HTTPS fixtures for smoke-model-picker.py --provider-tls-only (OpenSSL CLI)."""
from contextlib import contextmanager
from http.server import BaseHTTPRequestHandler, HTTPServer
import json
import multiprocessing
from pathlib import Path
import ssl
import subprocess
import tempfile


class Gateway(BaseHTTPRequestHandler):
    def do_GET(self):
        if self.path.startswith('/v1/models?') and self.headers.get('Authorization') == 'Bearer fixture-key':
            self.send_response(200)
            self.send_header('Content-Type', 'application/json')
            self.end_headers()
            self.wfile.write(b'{"data":[{"id":"from-private-catalog"}]}')
            return
        # The gateway-convention catalog intentionally requires authorization.
        self.send_error(401)

    def do_POST(self):
        if self.headers.get('Authorization') != 'Bearer fixture-key':
            self.send_error(401)
            return
        request = json.loads(self.rfile.read(int(self.headers['Content-Length'])))
        reply = 'verified-' + request['messages'][-1]['content']
        self.send_response(200)
        self.send_header('Content-Type', 'text/event-stream')
        self.end_headers()
        chunk = {'choices': [{'index': 0, 'delta': {'content': reply}}]}
        self.wfile.write(f'data: {json.dumps(chunk)}\n\n'.encode() +
                         b'data: {"choices":[{"index":0,"delta":{},"finish_reason":"stop"}]}\n\ndata: [DONE]\n\n')

    def log_message(self, *args):
        pass


@contextmanager
def gateway(root, certificate):
    context = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
    context.load_cert_chain(root / certificate, root / 'leaf.key')
    with HTTPServer(('127.0.0.1', 0), Gateway) as server:
        server.socket = context.wrap_socket(server.socket, server_side=True)
        child = multiprocessing.get_context('fork').Process(target=server.serve_forever)
        child.start()
        try:
            yield server.server_port
        finally:
            child.terminate()
            child.join()


def verify(binary, Session):
    with tempfile.TemporaryDirectory(prefix='ahi-tls-', dir='/tmp') as temp:
        root = Path(temp)
        state = root / 'state'
        state.mkdir()
        env = {'HOME': temp, 'TLS_FIXTURE_KEY': 'fixture-key'}

        def openssl(*args):
            subprocess.run(['openssl', *args], cwd=root, capture_output=True, check=True)

        openssl('req', '-x509', '-newkey', 'rsa:2048', '-nodes', '-subj', '/CN=Test CA',
                '-keyout', 'ca.key', '-out', 'ca.pem', '-addext', 'basicConstraints=critical,CA:TRUE')
        openssl('req', '-newkey', 'rsa:2048', '-nodes', '-subj', '/CN=localhost',
                '-keyout', 'leaf.key', '-out', 'leaf.csr')
        (root / 'index').touch()
        (root / 'serial').write_text('01\n')
        (root / 'ca.cnf').write_text('''[ca]
default_ca=fixture
[fixture]
database=index
serial=serial
new_certs_dir=.
certificate=ca.pem
private_key=ca.key
default_md=sha256
policy=subject
unique_subject=no
x509_extensions=leaf
[subject]
commonName=supplied
[leaf]
subjectAltName=IP:127.0.0.1
basicConstraints=CA:FALSE
''')
        for cert, validity in [('valid.pem', ['-days', '1']), ('expired.pem', [
                '-startdate', '200101000000Z', '-enddate', '200102000000Z'])]:
            openssl('ca', '-config', 'ca.cnf', '-batch', '-notext', '-in', 'leaf.csr', *validity, '-out', cert)

        def ahi(*args):
            return subprocess.run([binary, '--state-dir', state, *args], cwd=root,
                                  env=env, input='', capture_output=True, text=True, timeout=20)

        def turn(provider, expected, ok=False):
            result = ahi('exec', '--standalone', '--model', provider + '/fixture', '-p', 'exec')
            output = result.stdout + result.stderr
            assert (result.returncode == 0) == ok and expected in output, output
            assert 'fixture-key' not in output, output

        def configure(port):
            entry = {'baseUrl': f'https://127.0.0.1:{port}/v1', 'api': 'openai-completions',
                     'apiKey': '$TLS_FIXTURE_KEY', 'models': [{'id': 'fixture'}]}
            local = dict(entry, tlsCaFile=str(root / 'ca.pem'))
            (root / 'mixed.pem').write_bytes((root / 'ca.pem').read_bytes() + b'broken certificate')
            providers = {'local': local, 'untrusted': entry,
                         'standard': dict(local, api='openai-responses'),
                         'wronghost': dict(local, baseUrl=f'https://localhost:{port}/v1'),
                         'missing': dict(local, tlsCaFile=str(root / 'missing')),
                         'invalid': dict(local, tlsCaFile=str(root / 'mixed.pem'))}
            (state / 'models.json').write_text(json.dumps({'providers': providers}))

        with gateway(root, 'expired.pem') as port:
            configure(port)
            turn('local', 'certificate verification failed')
        with gateway(root, 'valid.pem') as port:
            configure(port)
            turn('untrusted', 'certificate verification failed')
            turn('wronghost', 'certificate verification failed')
            turn('missing', 'cannot read tlsCaFile')
            turn('invalid', 'expected a PEM bundle')
            turn('local', 'verified-exec', ok=True)
            catalog = ahi('tui', '--standalone', '--refresh')
            assert '401' in catalog.stdout + catalog.stderr, catalog
            cache = json.loads((state / 'catalogs/standard.json').read_text())
            assert cache['models'] == ['from-private-catalog'], cache
            # Resume the real successful exec session through both TUI transports.
            sid = next(p.stem for p in (state / 'sessions').glob('*.jsonl') if 'verified-exec' in p.read_text())
            for mode in ('standalone', 'server'):
                options = ('--standalone',) if mode == 'standalone' else ()
                if not options:
                    assert ahi('serve', 'start').returncode == 0
                chat = Session(state, cwd=root, command=('tui', '--session', sid, *options),
                               environment={'TLS_FIXTURE_KEY': 'fixture-key' if options else 'not-the-server-key'})
                try:
                    chat.expect('(local) fixture')
                    chat.send(mode + '\r')
                    chat.expect('verified-' + mode)
                    chat.send('/quit\r')
                    chat.finish()
                finally:
                    chat.close()
                    if not options:
                        ahi('serve', 'stop')
    print('PASS: provider-scoped TLS, certificate failures, catalog 401, standalone exec/TUI and server-backed TUI')
