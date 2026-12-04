#!/bin/sh
# Cross-checks the generator's signatures with xmlsec1 (libxmlsec1 1.2.x):
# prints OK or FAIL for each case, verifying with each IdP certificate.
# Usage: check_valid.sh KEYDIR CASEDIR
K=$1; C=$2
for f in "$C"/*.xml; do
  n=$(basename "$f" .xml); [ "$n" = metadata ] && continue
  r=FAIL
  for cert in "$K/idp.crt.pem" "$K/idp2.crt.pem"; do
    if xmlsec1 --verify --id-attr:ID urn:oasis:names:tc:SAML:2.0:assertion:Assertion \
        --id-attr:ID urn:oasis:names:tc:SAML:2.0:protocol:Response \
        --pubkey-cert-pem "$cert" "$f" >/dev/null 2>&1; then r=OK; fi
  done
  printf '%-40s %s\n' "$n" "$r"
done
