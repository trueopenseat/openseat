"""Generates the responses for the Hub's own checks (check 9 to 11 of the
stage 3c design), with the signer of make_cases.py.

Usage: python3 -I make_hub_cases.py KEYDIR OUTDIR

Runs make_cases.py (into a temporary directory, whose output is discarded)
to reuse its signer and templates, then writes OUTDIR/<case>.xml and
OUTDIR/hub-cases.tsv. Every response here is signed by the test IdP key and
valid at 2026-12-04T12:00:00Z for the request _req-7f3a9c2e5b1d4a68; what
differs is what the Hub, not the library, decides about.
"""
import os, runpy, sys, tempfile

HERE = os.path.dirname(os.path.abspath(__file__))
KEYDIR, OUT = sys.argv[1], sys.argv[2]
os.makedirs(OUT, exist_ok=True)

with tempfile.TemporaryDirectory() as scratch:
    saved = sys.argv
    sys.argv = [saved[0], KEYDIR, scratch]
    g = runpy.run_path(os.path.join(HERE, "make_cases.py"))
    sys.argv = saved

E, SAML, t, assertion, response, sign = g["E"], g["SAML"], g["t"], g["assertion"], g["response"], g["sign"]
from lxml import etree

CASES = []


def case(name, desc, root):
    CASES.append((name, desc))
    text = etree.tostring(root, xml_declaration=True, encoding="UTF-8").decode()
    open(f"{OUT}/{name}.xml", "w").write(text)


def q(tag):
    return "{%s}%s" % (SAML, tag)


def attrs(a, items):
    """Replaces the attribute statement with `items`: (name, [values])."""
    st = a.find(q("AttributeStatement"))
    for c in list(st):
        st.remove(c)
    for name, values in items:
        st.append(E("Attribute", attrib={"Name": name}, children=[E("AttributeValue", text=v) for v in values]))


def authn(a, **attrib):
    st = a.find(q("AuthnStatement"))
    for k, v in attrib.items():
        st.set(k, v)


def signed(a):
    sign(a)
    return response(a)


FULL = [
    ("oid", ["0b5e-member"]),
    ("username", ["member"]),
    ("email", ["member@example.org"]),
    ("displayName", ["Member Forty-Two"]),
    ("groups", ["staff", "analysts"]),
]

a = assertion(); attrs(a, FULL); authn(a, SessionNotOnOrAfter=t(3600))
case("hub-mapping", "Every mapped attribute once, groups twice; SessionNotOnOrAfter in an hour", signed(a))

a = assertion(); attrs(a, FULL); authn(a, AuthnInstant=t(-3600))
case("hub-stale-authn", "As hub-mapping, signed in at the provider an hour ago", signed(a))

a = assertion(); attrs(a, FULL)
a.remove(a.find(q("AuthnStatement")))
case("hub-no-authn-statement", "No AuthnStatement: the library falls back to IssueInstant for the sign-in time", signed(a))

a = assertion(); attrs(a, FULL); authn(a, SessionNotOnOrAfter=t(-30))
case("hub-session-ended", "SessionNotOnOrAfter 30 seconds ago (within the library's clock difference)", signed(a))

a = assertion(); attrs(a, [("oid", ["0b5e-member", "0b5e-admin"])] + FULL[1:])
case("hub-two-subjects", "The subject attribute with two values", signed(a))

a = assertion(); attrs(a, [FULL[0], ("username", ["member", "admin"])] + FULL[2:])
case("hub-two-usernames", "The user-name attribute with two values", signed(a))

a = assertion(); attrs(a, FULL[:2] + [("email", ["a@example.org", "b@example.org"]), ("displayName", ["A", "B"]), FULL[4]])
case("hub-two-emails", "E-mail and display name with two values each", signed(a))

a = assertion(); attrs(a, FULL[:4] + [("groups", [f"g{i:04}" for i in range(1001)])])
case("hub-1001-groups", "1,001 group values", signed(a))

a = assertion(); attrs(a, FULL[:4] + [("groups", [f"g{i:04}" for i in range(1000)])])
case("hub-1000-groups", "1,000 group values", signed(a))

a = assertion(); attrs(a, FULL[:4] + [("groups", ["g" * 257])])
case("hub-long-group", "A group value of 257 bytes", signed(a))

a = assertion(); attrs(a, FULL[:4] + [("groups", [])])
case("hub-empty-groups", "The groups attribute with no value", signed(a))

a = assertion(); attrs(a, FULL[:4])
case("hub-no-groups", "No groups attribute", signed(a))

a = assertion(subject="m" * 256); attrs(a, FULL)
case("hub-long-subject", "A persistent name id of 256 bytes", signed(a))

a = assertion(); attrs(a, FULL)
a.find(q("Subject") + "/" + q("SubjectConfirmation") + "/" + q("SubjectConfirmationData")).attrib.pop("InResponseTo")
r = response(a); r.attrib.pop("InResponseTo"); sign(a)
case("hub-no-inresponseto", "Neither the assertion's confirmation nor the response names a request", r)

a = assertion(); attrs(a, FULL)
a.find(q("Conditions")).append(E("OneTimeUse"))
case("hub-one-time-use", "Conditions with OneTimeUse", signed(a))

a = assertion(aid="_a-0002"); attrs(a, FULL)
case("hub-second-assertion-id", "As hub-mapping without SessionNotOnOrAfter, another assertion id", signed(a))

# For the Hub's in-process tests, which sign in more than once and so need
# assertion ids not used before.
a = assertion(aid="_a-0003"); attrs(a, FULL[:4])
case("hub-later-no-groups", "As hub-no-groups, another assertion id", signed(a))

a = assertion(aid="_a-0004"); attrs(a, FULL[:4] + [("groups", [])])
case("hub-later-empty-groups", "As hub-empty-groups, another assertion id", signed(a))

a = assertion(aid="_a-0005", subject="member-0099"); attrs(a, FULL)
case("hub-other-subject", "As hub-mapping for the name id member-0099, another assertion id", signed(a))

# Stage 5 (C39): an assertion id longer than the 1024 bytes the Hub stores.
a = assertion(aid="_" + "a" * 1024); attrs(a, FULL)
case("hub-long-assertion-id", "As hub-mapping with an assertion id of 1025 bytes", signed(a))

with open(f"{OUT}/hub-cases.tsv", "w") as f:
    for n, d in CASES:
        f.write(f"{n}\t{d}\n")
print(len(CASES), "hub cases")
