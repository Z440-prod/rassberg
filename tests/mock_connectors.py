#!/usr/bin/env python3
"""Runs a debug build of Rassberg against a local stand-in for Binance, Revolut X, Robinhood and Enable Banking.

The stand-in checks every request the way the real service documents it, using the `cryptography` package instead of the
code under test, and answers with the documented response shapes. No real account or key is involved.
Usage: cargo build && python3 -I tests/mock_connectors.py
"""
import base64, hashlib, hmac, json, os, pathlib, ssl, subprocess, tempfile, threading, time, urllib.parse, urllib.request, http.cookiejar
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from cryptography.hazmat.primitives import hashes, serialization as ser
from cryptography.hazmat.primitives.asymmetric import ed25519, padding, rsa

ROOT = pathlib.Path(__file__).resolve().parent.parent
ED = ed25519.Ed25519PrivateKey.generate(); RSA = rsa.generate_private_key(65537, 2048)
pem = lambda k: k.private_bytes(ser.Encoding.PEM, ser.PrivateFormat.PKCS8, ser.NoEncryption()).decode()
seed = base64.b64encode(ED.private_bytes(ser.Encoding.Raw, ser.PrivateFormat.Raw, ser.NoEncryption())).decode()
SEEN, ERR = [], []
b64u = lambda s: base64.urlsafe_b64decode(s + '=' * (-len(s) % 4))

class H(BaseHTTPRequestHandler):
    def log_message(self, *a): pass
    def out(self, o, c=200):
        b = json.dumps(o).encode(); self.send_response(c); self.send_header('content-length', str(len(b))); self.end_headers(); self.wfile.write(b)
    def do_GET(self): self.go(b'')
    def do_POST(self): self.go(self.rfile.read(int(self.headers.get('content-length') or 0)))
    def go(self, body):
        host, _, rest = self.path[1:].partition('/'); rest = '/' + rest; path, _, qs = rest.partition('?'); q = dict(urllib.parse.parse_qsl(qs)); h = self.headers
        SEEN.append((self.command, host, path, q))
        try: self.out(getattr(self, host.replace('.', '_'))(path, qs, q, body, h, rest))
        except KeyError as e: self.out({'code': -1, 'msg': f'unknown {e}'}, 404)
        except Exception as e: ERR.append(f'{self.path[:90]}: {type(e).__name__} {e}'); self.out({'code': -1022, 'msg': 'Signature for this request is not valid.'}, 400)
    def api_binance_com(self, path, qs, q, body, h, rest):
        msg, _, sig = qs.rpartition('&signature='); assert hmac.compare_digest(hmac.new(b'binance-secret', msg.encode(), hashlib.sha256).hexdigest(), sig)
        assert abs(time.time() * 1000 - int(q['timestamp'])) < 10000 and h['X-MBX-APIKEY'] in ('readonly', 'canwithdraw')
        return {'/sapi/v1/account/apiRestrictions': {'enableReading': True, 'enableWithdrawals': h['X-MBX-APIKEY'] == 'canwithdraw'},
                '/api/v3/account': {'balances': [{'asset': 'BTC', 'free': '0.5', 'locked': '0.1'}, {'asset': 'LDETH', 'free': '2', 'locked': '0'}, {'asset': 'USDT', 'free': '100.5', 'locked': '0'}]},
                '/api/v3/order/test': {}, '/api/v3/order': {'orderId': 77, 'status': 'FILLED', 'executedQty': '0.0005', 'cummulativeQuoteQty': '22.40'}}[path]
    def revx_revolut_com(self, path, qs, q, body, h, rest):
        assert h['X-Revx-API-Key'] == 'revx-key' and abs(time.time() * 1000 - int(h['X-Revx-Timestamp'])) < 10000
        ED.public_key().verify(base64.b64decode(h['X-Revx-Signature']), (h['X-Revx-Timestamp'] + self.command + path + qs).encode() + body)
        return {'/api/1.0/balances': [{'currency': 'BTC', 'available': '1.25', 'reserved': '0.1', 'total': '1.35'}, {'currency': 'EUR', 'available': '50', 'total': '50'}]}[path]
    def trading_robinhood_com(self, path, qs, q, body, h, rest):
        assert abs(time.time() - int(h['x-timestamp'])) < 30
        ED.public_key().verify(base64.b64decode(h['x-signature']), (h['x-api-key'] + h['x-timestamp'] + rest + self.command).encode() + body)
        page = {'BTC': '0.01'} if 'cursor' not in q else {'DOGE': '900'}
        return {'/api/v1/crypto/trading/holdings/': {'next': None if 'cursor' in q else 'https://trading.robinhood.com/api/v1/crypto/trading/holdings/?cursor=abc', 'previous': None,
                'results': [{'account_number': 'x', 'asset_code': a, 'total_quantity': n, 'quantity_available_for_trading': n} for a, n in page.items()]}}[path]
    def api_enablebanking_com(self, path, qs, q, body, h, rest):
        head, pay, sig = h['Authorization'].removeprefix('Bearer ').split('.')
        RSA.public_key().verify(b64u(sig), f'{head}.{pay}'.encode(), padding.PKCS1v15(), hashes.SHA256()); H_, P_ = json.loads(b64u(head)), json.loads(b64u(pay))
        assert H_ == {'typ': 'JWT', 'alg': 'RS256', 'kid': 'app-1'} and P_['iss'] == 'enablebanking.com' and P_['aud'] == 'api.enablebanking.com' and 0 < P_['exp'] - P_['iat'] <= 86400
        b = json.loads(body or b'{}')
        if path == '/aspsps': assert q['country'] == 'SI'; return {'aspsps': [{'name': 'NLB', 'country': 'SI'}, {'name': 'OTP banka', 'country': 'SI', 'maximum_consent_validity': 15552000}]}
        if path == '/auth':
            assert b['aspsp'] == {'name': 'OTP banka', 'country': 'SI'} and b['psu_type'] == 'personal' and b['redirect_url'].endswith('/bank/callback') and b['access']['valid_until'].endswith('Z')
            H.state = b['state']; return {'url': 'https://bank.example/approve', 'authorization_id': 'a'}
        if path == '/sessions': assert b == {'code': 'code-1'}; return {'session_id': 's', 'accounts': [{'uid': 'acc-1', 'name': 'Osebni račun', 'currency': 'EUR'}], 'access': {'valid_until': '2027-06-01T00:00:00Z'}}
        if path == '/accounts/acc-1/balances': return {'balances': [{'name': 'Booked', 'balance_amount': {'currency': 'EUR', 'amount': '900.00'}, 'balance_type': 'CLBD'}, {'name': 'Available', 'balance_amount': {'currency': 'EUR', 'amount': '1234.56'}, 'balance_type': 'ITAV'}]}
        if path == '/accounts/acc-1/transactions':
            t = lambda r, a, d, who, info, st='BOOK': {'entry_reference': r, 'transaction_amount': {'currency': 'EUR', 'amount': a}, 'credit_debit_indicator': d, 'status': st, 'booking_date': time.strftime('%Y-%m-%d'), ('creditor' if d == 'DBIT' else 'debtor'): {'name': who}, 'remittance_information': [info]}
            if 'continuation_key' not in q: return {'transactions': [t('r1', '45.10', 'DBIT', 'MERCATOR D.D.', 'nakup'), t('r2', '9.99', 'DBIT', 'X', 'pending one', 'PDNG')], 'continuation_key': 'k2'}
            assert q['continuation_key'] == 'k2'; return {'transactions': [t('r3', '1850.00', 'CRDT', 'Podjetje d.o.o.', 'plača')], 'continuation_key': None}
        raise KeyError(path)

srv = ThreadingHTTPServer(('127.0.0.1', 0), H); threading.Thread(target=srv.serve_forever, daemon=True).start()
tmp = tempfile.TemporaryDirectory(); d = pathlib.Path(tmp.name); BIN = str(ROOT / 'target/debug/rassberg'); PORT = 19555
subprocess.run([BIN, 'init', '--dir', d], check=True); subprocess.run([BIN, 'set-password', '--dir', d], input=b'mock-password-1', check=True)
(d / 'rassberg.toml').write_text(f'role="alpha"\nbind="127.0.0.1:{PORT}"\nnames=["localhost","127.0.0.1"]\nlive_trading=true\nlive_max_order=25.0\n')
proc = subprocess.Popen([BIN, 'run', '--dir', d], env={**os.environ, 'RASSBERG_MOCK': f'http://127.0.0.1:{srv.server_port}'}, stderr=subprocess.DEVNULL, stdout=subprocess.DEVNULL)
class NoRedirect(urllib.request.HTTPRedirectHandler):
    def redirect_request(self, *a): return None
ctx = ssl.create_default_context(cadata=json.loads((d / 'cluster.json').read_text())['ca_cert'])
o = urllib.request.build_opener(urllib.request.HTTPSHandler(context=ctx), urllib.request.HTTPCookieProcessor(http.cookiejar.CookieJar()), NoRedirect)
def call(p, b=None):
    r = urllib.request.Request(f'https://localhost:{PORT}{p}', None if b is None else json.dumps(b).encode(), {'content-type': 'application/json', 'x-rassberg': '1'})
    try:
        with o.open(r, timeout=40) as x: return x.status, json.loads(x.read() or b'null')
    except urllib.error.HTTPError as e:
        t = e.read().decode(); return e.code, json.loads(t) if t.startswith('{') else t
bad = 0
def check(name, ok, info=''):
    global bad; bad += not ok; print('ok  ' if ok else 'FAIL', name, '' if ok else info)
try:
    for _ in range(60):
        try: call('/healthz'); break
        except OSError: time.sleep(.25)
    call('/api/login', {'password': 'mock-password-1'}); con = lambda t, **f: call('/api/connect', {'type': t, 'label': t, 'fields': f})
    hold = lambda label: {r['asset']: r['qty'] for r in call('/api/port')[1]['portfolio']['rows'] if r['label'] == label}
    r = con('binance', key='readonly', secret='binance-secret'); check('Binance connects with a read-only key', r[0] == 200, r); bid = r[1].get('id')
    check('Binance balances, locked and earn included', hold('binance') == {'BTC': .6, 'ETH': 2, 'USDT': 100.5}, hold('binance'))
    r = con('binance', key='canwithdraw', secret='binance-secret'); check('Binance key that can withdraw is refused', r[0] == 400 and 'withdraw' in r[1]['error'], r)
    r = con('binance', key='readonly', secret='wrong'); check('wrong Binance secret is refused', r[0] == 400, r); ERR.clear()
    r = con('revolutx', key='revx-key', secret=pem(ED)); check('Revolut X connects', r[0] == 200, (r, ERR)); check('Revolut X balances', hold('revolutx') == {'BTC': 1.35, 'EUR': 50}, hold('revolutx'))
    r = con('robinhood', key='rh-key', secret=seed); check('Robinhood connects', r[0] == 200, (r, ERR)); check('Robinhood holdings across two pages', hold('robinhood') == {'BTC': .01, 'DOGE': 900}, hold('robinhood'))
    r = con('bank', app_id='app-1', secret=pem(RSA), country='si', bank='otp'); check('bank approval starts', r[0] == 200 and r[1]['open'] == 'https://bank.example/approve', (r, ERR))
    check('forged bank callback is refused', call('/bank/callback?code=code-1&state=' + H.state[:-4] + '0000')[0] == 400)
    r = call('/bank/callback?code=code-1&state=' + H.state); check('bank approval completes', r[0] == 303, r); time.sleep(3)
    check('bank balance is the available one', hold('bank') == {'EUR': 1234.56}, hold('bank'))
    tx = sorted((t['amount'], t['category']) for t in call('/api/money')[1]['recent']); check('bank payments: two pages, pending left out', tx == [(-45.1, 'groceries'), (1850.0, 'salary')], tx)
    n = len(call('/api/money')[1]['recent']); call('/api/resync', {'id': r[1] if isinstance(r[1], str) else ''}); aid = [a['id'] for a in call('/api/port')[1]['accounts'] if a['type'] == 'bank'][0]; call('/api/resync', {'id': aid}); check('second bank sync adds no duplicates', len(call('/api/money')[1]['recent']) == n)
    od = lambda **k: call('/api/order', {'real': True, 'account': bid, 'sym': 'BTCUSDT', 'side': 'buy', 'amount': 22.4, 'confirm': 'BUY BTCUSDT', **k}); orders = lambda: [x[2] for x in SEEN if x[0] == 'POST' and x[1] == 'api.binance.com']
    check('real order above the limit is refused', od(amount=26)[0] == 400 and not orders()); check('real order without exact confirmation is refused', od(confirm='buy')[0] == 400 and not orders())
    for _ in range(40):
        r = od()
        if 'standby' not in str(r[1]): break
        time.sleep(2)
    check('real order: test call first, then the order', r[0] == 200 and orders() == ['/api/v3/order/test', '/api/v3/order'], (r, orders()))
    raw = (d / 'rassberg.db').read_bytes() + (d / 'rassberg.db-wal').read_bytes(); check('no secret is stored readable', not any(s in raw for s in (b'binance-secret', seed.encode(), pem(RSA).splitlines()[3].encode())))
    acc = json.dumps(call('/api/port')[1]['accounts']); check('no secret reaches the browser', 'sealed' not in acc and 'binance-secret' not in acc)
    check('every signature was accepted', not ERR, ERR)
finally:
    proc.terminate(); proc.wait(10); tmp.cleanup()
print('all connector checks passed' if not bad else f'{bad} FAILED'); raise SystemExit(bool(bad))
