# A script that runs to completion. It prints a marker, shows that the
# package of its lockfile can be imported, and exits.
import os

import idna

print("OPENSEAT_FIXTURE script-python")
print("idna", idna.__version__)
print("run", os.environ.get("OPENSEAT_RUN", ""))
print("space", os.environ.get("OPENSEAT_SPACE", ""))
