"""Makes the test keys and certificates: the IdP's signing key, a second
IdP key (rotation), and an attacker's key. Run once; the outputs are kept."""
import datetime, sys, os
from cryptography import x509
from cryptography.x509.oid import NameOID
from cryptography.hazmat.primitives import hashes, serialization
from cryptography.hazmat.primitives.asymmetric import rsa

out = sys.argv[1]
os.makedirs(out, exist_ok=True)
for name, cn in [("idp", "idp.example.test"), ("idp2", "idp.example.test rollover"), ("attacker", "idp.example.test")]:
    key = rsa.generate_private_key(public_exponent=65537, key_size=2048)
    subj = x509.Name([x509.NameAttribute(NameOID.COMMON_NAME, cn)])
    now = datetime.datetime(2026, 1, 1, tzinfo=datetime.timezone.utc)
    cert = (x509.CertificateBuilder().subject_name(subj).issuer_name(subj)
            .public_key(key.public_key()).serial_number(x509.random_serial_number())
            .not_valid_before(now).not_valid_after(now + datetime.timedelta(days=3650 * 3))
            .sign(key, hashes.SHA256()))
    open(f"{out}/{name}.key.pem", "wb").write(key.private_bytes(
        serialization.Encoding.PEM, serialization.PrivateFormat.PKCS8, serialization.NoEncryption()))
    open(f"{out}/{name}.crt.pem", "wb").write(cert.public_bytes(serialization.Encoding.PEM))
