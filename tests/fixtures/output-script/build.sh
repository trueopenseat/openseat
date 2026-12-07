#!/bin/bash
# The run of the test content type `output-script`
# (tests/fixtures/output-type/output-script.star). It writes into the
# run's output what a rendered document would: a page, a file, and a
# directory with its own index. It needs bash and the base system only.
#
# Files of the bundle the tests add:
#   fail.txt  the run fails, with the file's text in its log;
#   word.txt  the word the page says it is, for versions;
#   hold.txt  a path; the run waits while that file exists;
#   plant.sh  run after the page is written (hostile-output's).
set -eu
out="${OPENSEAT_OUTPUT_DIR:?the run has an output directory}"
if [ -e fail.txt ]; then
  echo "cannot write the page: $(cat fail.txt)" >&2
  exit 1
fi
if [ -e hold.txt ]; then
  held="$(cat hold.txt)"
  while [ -e "$held" ]; do sleep 0.1; done
fi
word="the first version"
if [ -e word.txt ]; then
  word="$(cat word.txt)"
fi
page="<!doctype html>
<title>output-script</title>
<p>OPENSEAT_FIXTURE output-script</p>
<p>This is $word.</p>
<p>See the <a href=\"notes.txt\">notes</a>.</p>"
printf '%s\n' "$page" > "$out/index.html"
printf '%s\n' "$page" > "$out/report.html"
cp notes.txt "$out/notes.txt"
mkdir "$out/extra"
cp extra/index.html "$out/extra/index.html"
if [ -e plant.sh ]; then
  bash plant.sh
fi
