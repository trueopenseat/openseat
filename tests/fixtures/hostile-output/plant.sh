#!/bin/bash
# Run by Quarto after the render, inside the run's sandbox. It plants in
# the output directory what a published output may not hold. `HOSTILE`
# chooses what; the default is a link to a file of the host, /etc/passwd,
# or to the file HOSTILE_TARGET names.
set -u
out="${OPENSEAT_OUTPUT_DIR:?the run has an output directory}"
case "${HOSTILE:-link}" in
  link)
    ln -s "${HOSTILE_TARGET:-/etc/passwd}" "$out/passwd" ;;
  link-to-space)
    # A link to where another space's data would be.
    ln -s "${HOSTILE_TARGET:-/var/lib/openseat/spaces}" "$out/other-space" ;;
  pipe)
    mkfifo "$out/pipe" ;;
  setuid)
    cp /bin/true "$out/tool" && chmod 4755 "$out/tool" ;;
  hardlink)
    # A second name for a file outside the output.
    ln "${HOSTILE_TARGET:?a file to link to}" "$out/outside" ;;
  many)
    for n in $(seq 1 "${HOSTILE_FILES:-200}"); do echo "$n" > "$out/file-$n.txt"; done ;;
  large)
    head -c "${HOSTILE_BYTES:-3000000}" /dev/zero > "$out/large.bin" ;;
esac
echo "planted ${HOSTILE:-link}"
