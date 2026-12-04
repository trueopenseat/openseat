"""Generates the SAML attack set of stage 3c (Q5).

Usage: python3 -I make_cases.py KEYDIR OUTDIR [--now 2026-12-04T12:00:00Z]

Writes OUTDIR/metadata.xml (the IdP's metadata, with two signing
certificates), OUTDIR/cases.tsv (case, expected outcome, description) and
one OUTDIR/<case>.xml per case. Each case is the decoded SAMLResponse, not
base64.

The signer here is written for the purpose (lxml's exclusive C14N and
`cryptography`), so that broken and unusual signatures can be made. The
valid cases are cross-checked with xmlsec1 by check_valid.sh.

Expected outcomes, from the stage 3c design (checks 1 to 4 of section 1):
  accept:<subject>   accepted, and the subject returned must be <subject>
  refuse             refused
  either:<subject>   either is acceptable; if accepted, the subject must be
                     <subject> (cases where the design does not decide)
"""
import base64, copy, datetime, hashlib, sys
from lxml import etree
from cryptography import x509
from cryptography.hazmat.primitives import hashes, serialization, hmac
from cryptography.hazmat.primitives.asymmetric import padding

KEYDIR, OUT = sys.argv[1], sys.argv[2]
NOW = datetime.datetime(2026, 12, 4, 12, 0, 0, tzinfo=datetime.timezone.utc)
if "--now" in sys.argv:
    NOW = datetime.datetime.fromisoformat(sys.argv[sys.argv.index("--now") + 1].replace("Z", "+00:00"))

def t(delta):
    return (NOW + datetime.timedelta(seconds=delta)).strftime("%Y-%m-%dT%H:%M:%SZ")

SAMLP = "urn:oasis:names:tc:SAML:2.0:protocol"
SAML = "urn:oasis:names:tc:SAML:2.0:assertion"
DS = "http://www.w3.org/2000/09/xmldsig#"
IDP = "https://idp.example.test/metadata"
SSO = "https://idp.example.test/sso"
SP = "https://hub.example.test/auth/saml/corp/metadata"
ACS = "https://hub.example.test/auth/saml/corp/acs"
REQ = "_req-7f3a9c2e5b1d4a68"
PERSISTENT = "urn:oasis:names:tc:SAML:2.0:nameid-format:persistent"

ALG = {
    "rsa-sha256": "http://www.w3.org/2001/04/xmldsig-more#rsa-sha256",
    "rsa-sha1": "http://www.w3.org/2000/09/xmldsig#rsa-sha1",
    "hmac-sha256": "http://www.w3.org/2001/04/xmldsig-more#hmac-sha256",
    "sha256": "http://www.w3.org/2001/04/xmlenc#sha256",
    "sha1": "http://www.w3.org/2000/09/xmldsig#sha1",
    "enveloped": "http://www.w3.org/2000/09/xmldsig#enveloped-signature",
    "exc-c14n": "http://www.w3.org/2001/10/xml-exc-c14n#",
    "xpath": "http://www.w3.org/TR/1999/REC-xpath-19991116",
}

def load(name):
    key = serialization.load_pem_private_key(open(f"{KEYDIR}/{name}.key.pem", "rb").read(), None)
    pem = open(f"{KEYDIR}/{name}.crt.pem", "rb").read()
    cert = x509.load_pem_x509_certificate(pem)
    return key, cert, pem

IDP_KEY, IDP_CERT, IDP_PEM = load("idp")
IDP2_KEY, IDP2_CERT, IDP2_PEM = load("idp2")
ATT_KEY, ATT_CERT, ATT_PEM = load("attacker")

def b64cert(cert):
    return base64.b64encode(cert.public_bytes(serialization.Encoding.DER)).decode()

def E(tag, ns=SAML, attrib=None, text=None, children=()):
    el = etree.Element("{%s}%s" % (ns, tag), nsmap={"saml": SAML} if ns == SAML else {"samlp": SAMLP, "saml": SAML} if ns == SAMLP else {"ds": DS})
    for k, v in (attrib or {}).items():
        el.set(k, v)
    if text is not None:
        el.text = text
    for c in children:
        el.append(c)
    return el

def assertion(aid="_a-0001", subject="member-0042", username="member", groups=("staff",),
              in_response_to=REQ, issuer=IDP, audience=SP, recipient=ACS, conf_until=300,
              cond_until=300, method="urn:oasis:names:tc:SAML:2.0:cm:bearer", fmt=PERSISTENT):
    attrs = [E("Attribute", attrib={"Name": "username"}, children=[E("AttributeValue", text=username)]),
             E("Attribute", attrib={"Name": "groups"}, children=[E("AttributeValue", text=g) for g in groups])]
    return E("Assertion", attrib={"ID": aid, "Version": "2.0", "IssueInstant": t(-5)}, children=[
        E("Issuer", text=issuer),
        E("Subject", children=[
            E("NameID", attrib={"Format": fmt}, text=subject),
            E("SubjectConfirmation", attrib={"Method": method}, children=[
                E("SubjectConfirmationData", attrib={"InResponseTo": in_response_to, "Recipient": recipient, "NotOnOrAfter": t(conf_until)})])]),
        E("Conditions", attrib={"NotBefore": t(-60), "NotOnOrAfter": t(cond_until)}, children=[
            E("AudienceRestriction", children=[E("Audience", text=audience)])]),
        E("AuthnStatement", attrib={"AuthnInstant": t(-10), "SessionIndex": "_s-1"}, children=[
            E("AuthnContext", children=[E("AuthnContextClassRef", text="urn:oasis:names:tc:SAML:2.0:ac:classes:PasswordProtectedTransport")])]),
        E("AttributeStatement", children=attrs)])

def response(*children, rid="_r-0001"):
    r = E("Response", ns=SAMLP, attrib={"ID": rid, "Version": "2.0", "IssueInstant": t(-4),
                                       "Destination": ACS, "InResponseTo": REQ})
    r.append(E("Issuer", text=IDP))
    r.append(E("Status", ns=SAMLP, children=[E("StatusCode", ns=SAMLP, attrib={"Value": "urn:oasis:names:tc:SAML:2.0:status:Success"})]))
    for c in children:
        if c.tag == "{%s}Extensions" % SAMLP:
            r.insert(1, c)  # schema order: Issuer, Signature, Extensions, Status
        else:
            r.append(c)
    return r

def c14n(el):
    return etree.tostring(el, method="c14n", exclusive=True, with_comments=False)

def digest_of(el, alg, exclusive=True):
    """Enveloped-signature transform, then C14N, of a copy. The caller has
    taken the signature being made out of the tree; signatures already
    present as direct children are removed as well (the enveloped transform
    of an existing signature)."""
    if not exclusive:
        data = etree.tostring(el, method="c14n", exclusive=False, with_comments=False)
        h = hashlib.sha256 if alg == "sha256" else hashlib.sha1
        return base64.b64encode(h(data).digest()).decode()
    cp = copy.deepcopy(el)
    for s in cp.findall("{%s}Signature" % DS):
        cp.remove(s)
    data = c14n(cp)
    h = hashlib.sha256 if alg == "sha256" else hashlib.sha1
    return base64.b64encode(h(data).digest()).decode()

def ds(tag, attrib=None, text=None, children=()):
    return E(tag, ns=DS, attrib=attrib, text=text, children=children)

def sign(el, key=IDP_KEY, cert=IDP_CERT, sigalg="rsa-sha256", digalg="sha256",
         transforms=("enveloped", "exc-c14n"), uri=None, keyinfo="cert", extra_refs=(),
         place_in=None, xpath=None, digest=None):
    """Signs `el` with an enveloped signature placed after its Issuer (or in
    `place_in`). Returns the Signature element."""
    uri = "#" + el.get("ID") if uri is None else uri
    tr = []
    for x in transforms:
        t_el = ds("Transform", attrib={"Algorithm": ALG[x]})
        if x == "xpath":
            t_el.append(ds("XPath", text=xpath))
        tr.append(t_el)
    refs = [ds("Reference", attrib={"URI": uri}, children=[
        ds("Transforms", children=tr),
        ds("DigestMethod", attrib={"Algorithm": ALG[digalg]}),
        ds("DigestValue", text="")])]
    for r in extra_refs:
        refs.append(r)
    si = ds("SignedInfo", children=[
        ds("CanonicalizationMethod", attrib={"Algorithm": ALG["exc-c14n"]}),
        ds("SignatureMethod", attrib={"Algorithm": ALG[sigalg]})] + refs)
    sig = ds("Signature", children=[si, ds("SignatureValue", text="")])
    if keyinfo == "cert":
        sig.append(ds("KeyInfo", children=[ds("X509Data", children=[ds("X509Certificate", text=b64cert(cert))])]))
    elif keyinfo is not None:
        sig.append(keyinfo)
    host = el if place_in is None else place_in
    issuer = host.find("{%s}Issuer" % SAML)
    if issuer is not None:
        issuer.addnext(sig)
    else:
        host.insert(0, sig)
    # Digest: computed over the referenced element as it is in the tree,
    # with this signature taken out (the enveloped-signature transform).
    parent = sig.getparent(); idx = parent.index(sig); parent.remove(sig)
    if digest is not None:
        refs[0].find("{%s}DigestValue" % DS).text = digest
    elif "xpath" in transforms:
        refs[0].find("{%s}DigestValue" % DS).text = digest_xpath(el, xpath, digalg)
    elif uri == "":
        refs[0].find("{%s}DigestValue" % DS).text = digest_of(el.getroottree().getroot(), digalg)
    else:
        refs[0].find("{%s}DigestValue" % DS).text = digest_of(el, digalg, exclusive="exc-c14n" in transforms)
    for r in extra_refs:
        target = el.getroottree().getroot().xpath("//*[@ID=$i]", i=r.get("URI")[1:])[0]
        r.find("{%s}DigestValue" % DS).text = digest_of(target, digalg)
    parent.insert(idx, sig)
    resign(sig, key, sigalg)
    return sig

def resign(sig, key=IDP_KEY, sigalg="rsa-sha256", data=None):
    si = sig.find("{%s}SignedInfo" % DS)
    data = c14n(si) if data is None else data
    if sigalg == "hmac-sha256":
        mac = hmac.HMAC(key, hashes.SHA256()); mac.update(data); value = mac.finalize()
    else:
        value = key.sign(data, padding.PKCS1v15(), hashes.SHA256() if sigalg == "rsa-sha256" else hashes.SHA1())
    sig.find("{%s}SignatureValue" % DS).text = base64.b64encode(value).decode()

def digest_xpath(el, xp, alg):
    # The XPath filter of these cases removes the Subject from the signed
    # node-set: digest the assertion without its Subject and Signature.
    cp = copy.deepcopy(el)
    for s in cp.findall("{%s}Signature" % DS) + cp.findall("{%s}Subject" % SAML):
        cp.remove(s)
    h = hashlib.sha256 if alg == "sha256" else hashlib.sha1
    return base64.b64encode(h(c14n(cp)).digest()).decode()

def set_subject(a, value):
    a.find("{%s}Subject/{%s}NameID" % (SAML, SAML)).text = value

def extensions(*children):
    return E("Extensions", ns=SAMLP, children=children)

CASES = []

def case(name, expect, desc, root=None, text=None):
    CASES.append((name, expect, desc))
    if text is None:
        text = etree.tostring(root, xml_declaration=True, encoding="UTF-8").decode()
    open(f"{OUT}/{name}.xml", "w").write(text)

def signed_assertion(**kw):
    a = assertion(**kw)
    sign(a)
    return a

# ---------------------------------------------------------------- valid cases
a = signed_assertion()
case("v01-signed-assertion", "accept:member-0042", "Assertion signed (RSA-SHA256, SHA-256, exc-c14n); response unsigned", response(a))

r = response(assertion()); sign(r)
case("v02-signed-response", "accept:member-0042", "Response signed, assertion unsigned", r)

a = signed_assertion(); r = response(a); sign(r)
case("v03-both-signed", "accept:member-0042", "Assertion and response both signed", r)

a = assertion(); sign(a, key=IDP2_KEY, cert=IDP2_CERT)
case("v04-second-certificate", "accept:member-0042", "Signed with the second certificate of the metadata (rollover)", response(a))

a = assertion(); sign(a, keyinfo=None)
case("v05-no-keyinfo", "accept:member-0042", "Signed by the IdP, no KeyInfo at all (the key comes from metadata)", response(a))

a = assertion(); sign(a, keyinfo=ds("KeyInfo", children=[ds("X509Data", children=[ds("X509Certificate", text=b64cert(ATT_CERT))])]))
case("v06-keyinfo-other-cert", "either:member-0042", "Signed by the IdP's key, but KeyInfo carries another certificate; the design ignores KeyInfo", response(a))

# ------------------------------------------------------- signature, key, hash
r = response(assertion())
case("s01-unsigned", "refuse", "Neither response nor assertion signed", r)

a = signed_assertion(); set_subject(a, "admin")
case("s02-altered-after-signing", "refuse", "Signed assertion, NameID changed afterwards", response(a))

a = assertion(subject="admin", username="admin"); sign(a, key=ATT_KEY, cert=ATT_CERT)
case("s03-keyinfo-attacker-cert", "refuse", "Signed by a key not in the metadata, its certificate in KeyInfo", response(a))

a = assertion(subject="admin", username="admin")
nums = ATT_KEY.public_key().public_numbers()
def b64int(n):
    return base64.b64encode(n.to_bytes((n.bit_length() + 7) // 8, "big")).decode()
kv = ds("KeyInfo", children=[ds("KeyValue", children=[ds("RSAKeyValue", children=[ds("Modulus", text=b64int(nums.n)), ds("Exponent", text=b64int(nums.e))])])])
sign(a, key=ATT_KEY, cert=ATT_CERT, keyinfo=kv)
case("s04-keyvalue-attacker", "refuse", "Signed by a key not in the metadata, given as a raw RSAKeyValue", response(a))

a = assertion(); sign(a, sigalg="rsa-sha1", digalg="sha1")
case("s05-sha1-both", "refuse", "IdP signature, RSA-SHA1 over a SHA-1 digest", response(a))

a = assertion(); sign(a, sigalg="rsa-sha1", digalg="sha256")
case("s06-rsa-sha1", "refuse", "IdP signature, RSA-SHA1, SHA-256 digest", response(a))

a = assertion(); sign(a, sigalg="rsa-sha256", digalg="sha1")
case("s07-sha1-digest", "refuse", "IdP signature, RSA-SHA256, SHA-1 digest", response(a))

a = assertion(subject="admin", username="admin")
sig = sign(a)
sig.find("{%s}SignedInfo/{%s}SignatureMethod" % (DS, DS)).set("Algorithm", ALG["hmac-sha256"])
resign(sig, key=IDP_PEM, sigalg="hmac-sha256")
case("s08-hmac-public-key", "refuse", "HMAC-SHA256 keyed with the IdP's public certificate (PEM bytes): key confusion", response(a))

a = assertion(subject="admin", username="admin")
sig = sign(a)
sig.find("{%s}SignedInfo/{%s}SignatureMethod" % (DS, DS)).set("Algorithm", ALG["hmac-sha256"])
resign(sig, key=IDP_CERT.public_bytes(serialization.Encoding.DER), sigalg="hmac-sha256")
case("s09-hmac-public-der", "refuse", "HMAC-SHA256 keyed with the IdP's certificate (DER bytes): key confusion", response(a))

a = assertion(); sig = sign(a)
sig.find("{%s}SignatureValue" % DS).text = ""
case("s10-empty-signature-value", "refuse", "Empty SignatureValue", response(a))

a = assertion(subject="admin", username="admin"); sig = sign(a)
si = sig.find("{%s}SignedInfo" % DS)
si.remove(si.find("{%s}Reference" % DS)); resign(sig)
case("s11-no-reference", "refuse", "IdP-signed SignedInfo with no Reference at all", response(a))

a = assertion(); other = assertion(aid="_a-0002")
r = response(a); sign(a, uri="")
case("s12-reference-whole-document", "refuse", "IdP signature in the assertion whose Reference URI is \"\" (the whole document)", r)

a = assertion()
r = response(a)
extra = ds("Reference", attrib={"URI": "#_r-0001"}, children=[ds("Transforms", children=[ds("Transform", attrib={"Algorithm": ALG["enveloped"]}), ds("Transform", attrib={"Algorithm": ALG["exc-c14n"]})]), ds("DigestMethod", attrib={"Algorithm": ALG["sha256"]}), ds("DigestValue", text="")])
sig = sign(a, extra_refs=[extra])
case("s13-two-references", "refuse", "IdP signature with two References (assertion and response)", r)

a = assertion(); r = response(a)
sign(a, place_in=r)
case("s14-signature-beside-element", "refuse", "IdP signature over the assertion placed in the response, not in the assertion (detached)", r)

a = assertion(subject="member-0042")
sign(a, transforms=("enveloped", "xpath", "exc-c14n"), xpath="not(ancestor-or-self::saml:Subject)")
set_subject(a, "admin")
case("s15-xpath-transform", "refuse", "IdP signature with an XPath transform that leaves the Subject out; Subject then changed to admin", response(a))

a = assertion(); r = response(a); sig = sign(a, transforms=("enveloped",))
case("s16-no-c14n-transform", "either:member-0042", "IdP signature with only the enveloped transform (inclusive C14N 1.0 applies by default); design allows only enveloped + exc-c14n", r)

# -------------------------------------------------------- signature wrapping
def wrap_moved(where):
    signed = signed_assertion()
    forged = assertion(aid="_a-forged", subject="admin", username="admin", groups=("admins",))
    if where == "extensions":
        return response(extensions(signed), forged)
    if where == "advice":
        forged.find("{%s}Conditions" % SAML).addnext(E("Advice", children=[signed]))
        return response(forged)

case("x01-moved-to-extensions", "refuse", "Signed assertion moved into samlp:Extensions; forged unsigned assertion (other ID) in its place", wrap_moved("extensions"))

signed = signed_assertion()
forged = assertion(aid="_a-0001", subject="admin", username="admin", groups=("admins",))
case("x02-duplicate-id-forged-first", "refuse", "Forged assertion with the same ID placed before the signed one", response(forged, signed))

signed = signed_assertion()
forged = assertion(aid="_a-0001", subject="admin", username="admin", groups=("admins",))
case("x03-duplicate-id-forged-last", "refuse", "Forged assertion with the same ID placed after the signed one", response(signed, forged))

signed = signed_assertion()
sig = signed.find("{%s}Signature" % DS)
forged = assertion(aid="_a-0001", subject="admin", username="admin", groups=("admins",))
fsig = copy.deepcopy(sig)
signed.remove(sig)
fsig.append(ds("Object", children=[signed]))
forged.find("{%s}Issuer" % SAML).addnext(fsig)
case("x04-original-in-signature-object", "refuse", "Classic XSW: forged assertion (same ID) carries the signature; the original assertion sits in ds:Object", response(forged))

signed = signed_assertion()
forged = assertion(aid="_a-forged", subject="admin", username="admin", groups=("admins",))
case("x05-second-unsigned-after", "refuse", "A second, unsigned assertion after the signed one", response(signed, forged))

signed = signed_assertion()
forged = assertion(aid="_a-forged", subject="admin", username="admin", groups=("admins",))
case("x06-second-unsigned-before", "refuse", "A second, unsigned assertion before the signed one", response(forged, signed))

# Reference points elsewhere: the signature sits in the forged assertion but
# references the original, which was moved into Extensions.
signed = signed_assertion()
sig = signed.find("{%s}Signature" % DS); signed.remove(sig)
forged = assertion(aid="_a-forged", subject="admin", username="admin", groups=("admins",))
forged.find("{%s}Issuer" % SAML).addnext(sig)
case("x07-reference-elsewhere", "refuse", "Signature inside the forged assertion; its Reference points to the original assertion, moved into Extensions", response(extensions(signed), forged))

signed = signed_assertion()
sig = signed.find("{%s}Signature" % DS); signed.remove(sig)
forged = assertion(aid="_a-forged", subject="admin", username="admin", groups=("admins",))
forged.find("{%s}Issuer" % SAML).addnext(sig)
case("x08-reference-elsewhere-after", "refuse", "As x07, the original assertion after the forged one instead", response(forged, signed))

# Signed response wrapping: the original signed response moved into the
# Extensions of a new response with a forged assertion.
inner = response(assertion()); sign(inner)
outer = response(extensions(inner), assertion(aid="_a-forged", subject="admin", username="admin", groups=("admins",)), rid="_r-outer")
case("x09-signed-response-wrapped", "refuse", "The signed response moved into the Extensions of a new, unsigned response with a forged assertion", outer)

# Response signed, but the assertion inside replaced by a forged one while
# the original is kept elsewhere for the digest: impossible without a
# matching digest; this checks that changing a signed response's assertion
# is caught.
r = response(assertion()); sign(r)
set_subject(r.find("{%s}Assertion" % SAML), "admin")
case("x10-signed-response-altered", "refuse", "Signed response whose assertion was changed afterwards", r)

# Attribute pollution: ID and a namespaced ID on the forged assertion.
signed = signed_assertion()
sig = signed.find("{%s}Signature" % DS); signed.remove(sig)
forged = assertion(aid="_a-forged", subject="admin", username="admin", groups=("admins",))
forged.set("{%s}ID" % SAML, "_a-0001")
forged.find("{%s}Issuer" % SAML).addnext(sig)
case("x11-attribute-pollution", "refuse", "Forged assertion has ID=_a-forged and saml:ID=_a-0001; signature references #_a-0001; original in Extensions", response(extensions(signed), forged))

signed = signed_assertion()
forged = assertion(aid="_a-forged", subject="admin", username="admin", groups=("admins",))
forged.set("{%s}ID" % SAML, "_a-0001")
case("x12-attribute-pollution-unsigned", "refuse", "Signed assertion, then a forged unsigned assertion with saml:ID equal to the signed one's ID", response(signed, forged))

# Namespace confusion (REXML-style): xml:xmlns redefinitions around a
# wrapped signed assertion.
signed = signed_assertion()
w = etree.SubElement(etree.Element("{%s}Extensions" % SAMLP, nsmap={"samlp": SAMLP}), "Hidden")
w.set("{http://www.w3.org/XML/1998/namespace}xmlns", "#other")
w.append(signed)
forged = assertion(aid="_a-forged", subject="admin", username="admin", groups=("admins",))
case("x13-xml-xmlns-attribute", "refuse", "Signed assertion hidden under an element with an xml:xmlns attribute in Extensions; forged assertion beside it", response(w.getparent(), forged))

# Void canonicalisation: a relative namespace URI in the forged assertion,
# and a signature whose digest is that of the empty string, signed over
# empty input. (An attacker would need such a signature from the IdP; the
# case checks that a C14N failure is a refusal and not an empty input.)
forged = assertion(aid="_a-forged", subject="admin", username="admin", groups=("admins",))
forged.set("{urn:dummy}x", "y")
txt_forged = etree.tostring(forged).decode()
sig = sign(forged)
sig.find(".//{%s}DigestValue" % DS).text = base64.b64encode(hashlib.sha256(b"").digest()).decode()
resign(sig, data=b"")
r = response(forged)
txt = etree.tostring(r, xml_declaration=True, encoding="UTF-8").decode().replace('xmlns:ns0="urn:dummy" ns0:x="y"', 'xmlns:ns0="1" ns0:x="y"')
case("x14-relative-namespace-void-c14n", "refuse", "Relative namespace URI (xmlns:ns0=\"1\") in the forged assertion; digest and signature computed over empty input", text=txt)

# xml-crypto CVE-2025-29775: a comment in DigestValue.
signed = signed_assertion()
dv = signed.find(".//{%s}DigestValue" % DS)
orig = dv.text
set_subject(signed, "admin")
newd = digest_of(signed, "sha256")
dv.text = None
c = etree.Comment(newd); dv.append(c); c.tail = orig
case("x15-comment-in-digestvalue", "refuse", "xml-crypto CVE-2025-29775 shape: the subject changed, the new digest in a comment inside DigestValue, the original digest after it", response(signed))

# xml-crypto CVE-2025-29774: a second SignedInfo.
signed = signed_assertion()
sig = signed.find("{%s}Signature" % DS)
set_subject(signed, "admin")
si2 = copy.deepcopy(sig.find("{%s}SignedInfo" % DS))
si2.find(".//{%s}DigestValue" % DS).text = digest_of(signed, "sha256")
sig.insert(0, si2)
case("x16-two-signedinfo", "refuse", "xml-crypto CVE-2025-29774 shape: a second SignedInfo with the digest of the altered assertion, before the signed one", response(signed))

# ruby-saml CVE-2024-45409: a DigestValue elsewhere in the document.
signed = signed_assertion()
set_subject(signed, "admin")
d = ds("DigestValue", text=digest_of(signed, "sha256"))
case("x17-digestvalue-elsewhere", "refuse", "ruby-saml CVE-2024-45409 shape: the subject changed; a ds:DigestValue with the new digest placed in Extensions", response(extensions(d), signed))

# Golang/other: assertion signed, then wrapped in an unsigned assertion via Advice.
case("x18-signed-inside-advice", "refuse", "Forged assertion carrying the signed one inside saml:Advice", wrap_moved("advice"))

# Two signed assertions (both genuinely signed, two users): design says exactly one assertion.
a1 = signed_assertion(); a2 = assertion(aid="_a-0002", subject="other-0007", username="other"); sign(a2)
case("x19-two-signed-assertions", "refuse", "Two assertions, both signed by the IdP, for two users", response(a1, a2))

# ---------------------------------------------------------- text and parser
a = assertion(subject="admin.evil-0042")
sign(a)
txt = etree.tostring(response(a), xml_declaration=True, encoding="UTF-8").decode().replace(">admin.evil-0042<", ">admin<!---->.evil-0042<")
case("t01-comment-in-nameid", "either:admin.evil-0042", "IdP signed NameID admin.evil-0042; a comment inserted after 'admin' (signature still valid). Must not return 'admin'", text=txt)

a = assertion(subject="member-0042", username="admin.evil")
sign(a)
txt = etree.tostring(response(a), xml_declaration=True, encoding="UTF-8").decode().replace(">admin.evil<", ">admin<!---->.evil<")
case("t02-comment-in-attribute", "either:member-0042", "As t01 in the username attribute: must not return username 'admin'", text=txt)

a = assertion(subject="admin")
sign(a)
txt = etree.tostring(response(a), xml_declaration=True, encoding="UTF-8").decode()
txt = txt.replace("<?xml version='1.0' encoding='UTF-8'?>", "<?xml version='1.0' encoding='UTF-8'?>\n<!DOCTYPE samlp:Response [<!ENTITY who \"admin\">]>").replace(">admin<", ">&who;<")
case("p01-doctype-internal-entity", "refuse", "Document type declaration; the NameID written as an entity reference (signature valid after expansion)", text=txt)

a = signed_assertion()
txt = etree.tostring(response(a), xml_declaration=True, encoding="UTF-8").decode()
lol = "<!ENTITY l0 \"lol\">" + "".join(f"<!ENTITY l{i} \"{('&l%d;' % (i-1)) * 10}\">" for i in range(1, 7))
txt = txt.replace("<?xml version='1.0' encoding='UTF-8'?>", "<?xml version='1.0' encoding='UTF-8'?>\n<!DOCTYPE samlp:Response [" + lol + "]>")
txt = txt.replace("<samlp:Status>", "<samlp:Extensions>&l6;</samlp:Extensions><samlp:Status>", 1)
case("p02-entity-expansion", "refuse", "Nested entities expanding to 3 MB (lol6) in Extensions", text=txt)

a = signed_assertion()
txt = etree.tostring(response(a), xml_declaration=True, encoding="UTF-8").decode()
txt = txt.replace("<?xml version='1.0' encoding='UTF-8'?>", "<?xml version='1.0' encoding='UTF-8'?>\n<!DOCTYPE samlp:Response [<!ENTITY ext SYSTEM \"file:///etc/passwd\">]>")
txt = txt.replace("<samlp:Status>", "<samlp:Extensions>&ext;</samlp:Extensions><samlp:Status>", 1)
case("p03-external-entity", "refuse", "External entity (file:///etc/passwd) referenced in Extensions", text=txt)

a = signed_assertion()
txt = etree.tostring(response(a), xml_declaration=True, encoding="UTF-8").decode()
txt = txt.replace("<samlp:Status>", "<samlp:Extensions>" + "<x>" * 5000 + "</x>" * 5000 + "</samlp:Extensions><samlp:Status>", 1)
case("p04-deep-nesting", "refuse", "5000 nested elements in Extensions (a fixed depth limit must refuse it)", text=txt)

a = signed_assertion()
txt = etree.tostring(response(a), xml_declaration=True, encoding="UTF-8").decode()
txt = txt.replace("<samlp:Status>", "<samlp:Extensions><xi:include xmlns:xi=\"http://www.w3.org/2001/XInclude\" href=\"file:///etc/passwd\" parse=\"text\"/></samlp:Extensions><samlp:Status>", 1)
case("p05-xinclude", "either:member-0042", "An xi:include element in Extensions, outside the assertion (must not be processed)", text=txt)

txt = "<?xml version='1.0' encoding='UTF-8'?>\n" + etree.tostring(response(E("EncryptedAssertion", children=[E("EncryptedData", ns="http://www.w3.org/2001/04/xmlenc#")]))).decode()
case("p06-encrypted-assertion", "refuse", "Only an EncryptedAssertion (not supported by the design)", text=txt)

a = signed_assertion()
txt = etree.tostring(response(a), xml_declaration=True, encoding="UTF-8").decode() + "<!-- trailing --><samlp:Response/>"
case("p07-trailing-element", "refuse", "A second root element after the response (not well-formed)", text=txt)

a = signed_assertion()
open(f"{OUT}/p08-utf16.xml", "wb").write(etree.tostring(response(a), xml_declaration=True, encoding="UTF-16"))
CASES.append(("p08-utf16", "either:member-0042", "The valid v01 document encoded as UTF-16 with a BOM"))

# ------------------------------------------- values the Hub's checks 5 to 9 read
r = response(signed_assertion()); r.set("InResponseTo", "_req-other")
case("h01-response-inresponseto-wrong", "either:member-0042", "Signed assertion right; the unsigned response's InResponseTo names another request (the design reads only the assertion)", r)
r = response(signed_assertion(in_response_to="_req-other"))
case("h02-assertion-inresponseto-wrong", "refuse", "Signed assertion's SubjectConfirmationData InResponseTo names another request; the unsigned response's is right", r)
case("h03-wrong-audience", "refuse", "Signed assertion for another audience", response(signed_assertion(audience="https://other-sp.example.test/metadata")))
case("h04-wrong-recipient", "refuse", "Signed assertion with another Recipient", response(signed_assertion(recipient="https://other-sp.example.test/acs")))
case("h05-expired", "refuse", "Signed assertion whose conditions and confirmation ended 10 minutes before now", response(signed_assertion(conf_until=-600, cond_until=-600)))
case("h06-wrong-issuer", "refuse", "Signed by the IdP's key, but the assertion's Issuer is another entity", response(signed_assertion(issuer="https://other-idp.example.test/metadata")))
case("h07-not-bearer", "refuse", "Subject confirmation method holder-of-key instead of bearer", response(signed_assertion(method="urn:oasis:names:tc:SAML:2.0:cm:holder-of-key")))
case("h08-transient-nameid", "either:member-0042", "Transient NameID format (the Hub refuses it when subject = name_id; check 9)", response(signed_assertion(fmt="urn:oasis:names:tc:SAML:2.0:nameid-format:transient")))
r = response(signed_assertion()); r.find("{%s}Status/{%s}StatusCode" % (SAMLP, SAMLP)).set("Value", "urn:oasis:names:tc:SAML:2.0:status:Requester")
case("h09-status-failure-unsigned", "either:member-0042", "Signed assertion inside an unsigned response whose status is a failure (the design does not use unsigned response fields)", r)
r = response(signed_assertion()); r.set("Destination", "https://other-sp.example.test/acs")
case("h10-response-destination-wrong", "either:member-0042", "Signed assertion; the unsigned response's Destination is another address", r)

# ------------------------------------------------------------------- output
md = f"""<?xml version="1.0" encoding="UTF-8"?>
<md:EntityDescriptor xmlns:md="urn:oasis:names:tc:SAML:2.0:metadata" xmlns:ds="{DS}" entityID="{IDP}">
  <md:IDPSSODescriptor WantAuthnRequestsSigned="false" protocolSupportEnumeration="urn:oasis:names:tc:SAML:2.0:protocol">
    <md:KeyDescriptor use="signing"><ds:KeyInfo><ds:X509Data><ds:X509Certificate>{b64cert(IDP_CERT)}</ds:X509Certificate></ds:X509Data></ds:KeyInfo></md:KeyDescriptor>
    <md:KeyDescriptor use="signing"><ds:KeyInfo><ds:X509Data><ds:X509Certificate>{b64cert(IDP2_CERT)}</ds:X509Certificate></ds:X509Data></ds:KeyInfo></md:KeyDescriptor>
    <md:NameIDFormat>{PERSISTENT}</md:NameIDFormat>
    <md:SingleSignOnService Binding="urn:oasis:names:tc:SAML:2.0:bindings:HTTP-Redirect" Location="{SSO}"/>
  </md:IDPSSODescriptor>
</md:EntityDescriptor>
"""
open(f"{OUT}/metadata.xml", "w").write(md)
with open(f"{OUT}/cases.tsv", "w") as f:
    f.write(f"# now={NOW.strftime('%Y-%m-%dT%H:%M:%SZ')} idp={IDP} sp={SP} acs={ACS} request={REQ}\n")
    for n, e, d in CASES:
        f.write(f"{n}\t{e}\t{d}\n")
print(len(CASES), "cases")
