# SAML test responses

The attack set of stage 3c (research question Q5) and the responses for the
Hub's own checks, made ahead of time and checked in. The tests read them;
nothing here is generated during a build.

**The keys in `keys-test-only/` are test keys.** They were made for these
fixtures, sign nothing else, and must never be configured for a real
identity provider. Their certificates name `idp.example.test`.

| Path | What |
| --- | --- |
| `cases/*.xml` | The 61 decoded `SAMLResponse` documents of the research, unchanged. |
| `cases/cases.tsv` | Case, the research's expected outcome, description. The tests pin one outcome per case (`tests/saml_attacks.rs`); an "either" here is not a pass condition. |
| `cases/metadata.xml` | The identity provider's metadata: two signing certificates (`idp`, `idp2`). |
| `cases.sha256` | SHA-256 of the 61 documents, as the research published them. |
| `metadata-two-idps.xml` | Metadata describing two identity providers (refused). |
| `metadata-4096.xml` | Metadata with two 4096-bit certificates, for the tracker's size. |
| `cases/hub/*.xml`, `cases/hub/hub-cases.tsv` | Signed responses for checks 9 to 11: mapping, single values, groups, `AuthnInstant`, `SessionNotOnOrAfter`, `OneTimeUse`, no `InResponseTo`; later sign-ins of the same person without groups or with none, and another person, each with an assertion id of its own. |
| `keys-test-only/` | The test keys and certificates: the IdP's, the rollover key, an attacker's, and a 1024-bit RSA certificate (`weak-rsa1024.crt.pem`, no key kept) that metadata must not name. |
| `make_cases.py`, `keys.py`, `check_valid.sh` | The research's generator, key maker and `xmlsec1` cross-check, unchanged from `docs/research/data/sign-in/saml/` of the specification repository. |
| `make_hub_cases.py` | The generator of `cases/hub/`; it reuses `make_cases.py`'s signer. |
| `make_metadata_4096.py` | The generator of `metadata-4096.xml` (fresh keys, not kept). |

Every response is for the clock 2026-12-04T12:00:00Z, the request
`_req-7f3a9c2e5b1d4a68`, the Hub entity id
`https://hub.example.test/auth/saml/corp/metadata` and the assertion consumer
address `https://hub.example.test/auth/saml/corp/acs`. The tests fix the
request id with `Tracker::for_request_id` (feature `testing`).

## Regenerating

Python 3 with `lxml` and `cryptography` (the research used 6.1.3 and 50.0.1).
Run from this directory:

```sh
python3 -I make_cases.py keys-test-only cases          # the 61 cases, metadata.xml, cases.tsv
(cd cases && sha256sum -c ../cases.sha256)             # must match: the output is byte-identical
python3 -I make_hub_cases.py keys-test-only cases/hub  # the Hub cases
python3 -I make_metadata_4096.py metadata-4096.xml     # new keys each time
```

`check_valid.sh keys-test-only cases` verifies the signatures of the valid
cases with the `xmlsec1` command. New keys (`python3 -I keys.py DIR`) change
every document and `metadata.xml`; `cases.sha256` then no longer matches the
research and must be replaced on purpose.
