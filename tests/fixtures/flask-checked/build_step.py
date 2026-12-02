"""The build step of the content type `flask-built`. It reads a file of
the bundle and writes into the environment, which is what a build step is
for. `seed.txt` holding `fail` makes it fail."""

import os
import sys

bundle = os.path.dirname(os.path.abspath(__file__))
with open(os.path.join(bundle, "seed.txt"), encoding="utf-8") as file:
    seed = file.read().strip()
print(f"build step: seed {seed}, greeting {os.environ.get('BUILD_GREETING')}")
if seed == "fail":
    print("build step: the seed says fail", file=sys.stderr)
    sys.exit(3)
with open(sys.argv[1], "w", encoding="utf-8") as out:
    out.write(f"{os.environ.get('BUILD_GREETING')}:{seed}")
