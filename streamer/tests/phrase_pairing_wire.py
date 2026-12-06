#!/usr/bin/env python3
"""Independent Syzygy v2 wire client for the hosted Aphelion pairing gate."""
import hashlib
import hmac
import http.client
import os
import pathlib
import re
import selectors
import ssl
import struct
import subprocess
import tempfile
import urllib.error
import urllib.parse
import urllib.request
import xml.etree.ElementTree as ET

assert os.environ.get("GITHUB_ACTIONS") == "true"
root = pathlib.Path(__file__).resolve().parents[2]
fixtures = root / "streamer/tests/fixtures"
host = root / "target/debug/aphelion-video-host"

with tempfile.TemporaryDirectory(prefix="aphelion-phrase-") as directory:
    directory = pathlib.Path(directory)
    state = directory / "state"
    keyfile = directory / "client.pem.key"
    client_pem = subprocess.check_output(
        ["openssl", "x509", "-inform", "DER", "-in", str(fixtures / "client-cert.der")]
    )
    client_cert = directory / "client.pem"
    client_cert.write_bytes(client_pem)
    subprocess.run(["openssl", "pkey", "-inform", "DER", "-in", fixtures / "client-key.der",
                    "-out", keyfile], check=True)
    subprocess.run([host, "init", state, fixtures / "server-cert.der", fixtures / "server-key.der"],
                   check=True)
    phrase = subprocess.check_output([host, "pair-phrase", state]).strip()
    assert re.fullmatch(rb"[a-z]{1,9}( [a-z]{1,9}){5}", phrase)
    assert subprocess.check_output([host, "pair-phrase", state]).strip() == phrase
    assert (state / "pairing-phrase").stat().st_mode & 0o077 == 0
    key = hashlib.scrypt(phrase, salt=b"Syzygy pairing phrase v2",
                         n=32768, r=8, p=1, dklen=24, maxmem=64 << 20).hex().encode()

    with subprocess.Popen([host, "serve", state, "127.0.0.1", "0", "0", "1", "--phrase-pair"],
                          stdin=subprocess.PIPE, stdout=subprocess.PIPE) as process:
        try:
            with selectors.DefaultSelector() as selector:
                selector.register(process.stdout, selectors.EVENT_READ)
                if not selector.select(45):
                    raise RuntimeError("headless phrase host did not report readiness")
            ready = process.stdout.readline()
            ports = re.fullmatch(rb"READY http=127\.0\.0\.1:(\d+) https=127\.0\.0\.1:(\d+)\s*", ready)
            assert ports, "headless phrase host did not start"
            http_port, https_port = map(int, ports.groups())

            def call(path, **fields):
                url = f"http://127.0.0.1:{http_port}/{path}?{urllib.parse.urlencode(fields)}"
                try:
                    with urllib.request.urlopen(url, timeout=4) as response:
                        return response.status, ET.fromstring(response.read())
                except urllib.error.HTTPError as e:
                    return e.code, ET.fromstring(e.read())

            common = {"uniqueid": "client-v2", "devicename": "Occultation", "clientcert": client_pem.hex()}
            assert call("serverinfo")[1].findtext("syzygy_phrase_version") == "2"
            assert call("pair", syzygyphase="challenge", syzygytails=1, **common)[0] == 403

            def challenge():
                status, tree = call("pair", syzygyphase="challenge", **common)
                assert status == 200 and tree.findtext("paired") == "1"
                nonce = bytes.fromhex(tree.findtext("challenge"))
                assert len(nonce) == 32
                fields = (nonce, common["uniqueid"].encode(), hashlib.sha256(client_pem).digest())
                expected = b"Syzygy pairing v1" + b"".join(struct.pack(">I", len(x)) + x for x in fields)
                assert hmac.compare_digest(expected, bytes.fromhex(tree.findtext("authmessage")))
                return expected, bytes.fromhex(tree.findtext("plaincert")), nonce

            def signature(message):
                return subprocess.check_output(["openssl", "dgst", "-sha256", "-sign", keyfile],
                                               input=message).hex()

            def respond(proof, signature_value):
                return call("pair", syzygyphase="response", syzygyproof=proof,
                            clientsignature=signature_value, **common)

            bad_message, _, _ = challenge()
            assert respond("00" * 32, signature(bad_message))[0] == 403
            assert respond(hmac.new(key, bad_message, "sha256").hexdigest(), signature(bad_message))[0] == 403
            message, _, _ = challenge()
            assert respond(hmac.new(key, message, "sha256").hexdigest(), signature(bad_message))[0] == 403
            assert not list((state / "clients").glob("*.client"))

            message, server_pem, nonce = challenge()
            proof = hmac.new(key, message, "sha256").hexdigest()
            expected = hmac.new(key, b"Syzygy server confirmation v1" + message
                                + hashlib.sha256(server_pem).digest(), "sha256").hexdigest()
            classpath = os.environ.get("OCCULTATION_PAIRING_CLASSPATH")
            if classpath:
                packet = "\n".join((phrase.decode(), common["uniqueid"], nonce.hex(),
                                    client_pem.hex(), server_pem.hex())) + "\n"
                client_message, client_proof, client_confirmation = subprocess.check_output(
                    ["java", "-cp", classpath, "OccultationPhraseProof"],
                    input=packet, text=True, timeout=10,
                ).splitlines()
                assert bytes.fromhex(client_message) == message
                assert hmac.compare_digest(client_proof, proof)
                assert hmac.compare_digest(client_confirmation, expected)
                proof, expected = client_proof, client_confirmation
            code, result = respond(proof, signature(message))
            assert code == 200 and result.findtext("paired") == "1"
            assert hmac.compare_digest(expected, result.findtext("serverproof"))
            assert respond(hmac.new(key, message, "sha256").hexdigest(), signature(message))[0] == 403
            assert len(list((state / "clients").glob("*.client"))) == 1

            ctx = ssl.SSLContext(ssl.PROTOCOL_TLS_CLIENT)
            ctx.check_hostname = False
            ctx.verify_mode = ssl.CERT_NONE
            ctx.load_cert_chain(client_cert, keyfile)
            connection = http.client.HTTPSConnection("127.0.0.1", https_port, timeout=4, context=ctx)
            connection.connect()
            # Pin against the exact server certificate authenticated by the phrase.
            assert connection.sock.getpeercert(binary_form=True) == ssl.PEM_cert_to_DER_cert(server_pem.decode())
            connection.request("GET", "/pair?phrase=pairchallenge&uniqueid=client-v2")
            confirmed = connection.getresponse()
            assert confirmed.status == 200 and ET.fromstring(confirmed.read()).findtext("paired") == "1"
            connection.close()
            for _ in range(3):
                challenge()
            assert call("pair", syzygyphase="challenge", **common)[0] == 429
        finally:
            if process.poll() is None:
                process.stdin.write(b"stop\n")
                process.stdin.flush()
            process.wait(timeout=10)
            assert process.returncode == 0

print("Verified Syzygy v2 phrase, wrong proof, wrong signature, replay, rate limit, and paired TLS.")
