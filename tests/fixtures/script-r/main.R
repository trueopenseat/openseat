# A script that runs to completion. It prints a marker, shows that the
# package of its lockfile can be loaded, and exits.
library(R6)
cat("OPENSEAT_FIXTURE script-r\n")
cat("R6", as.character(packageVersion("R6")), "\n")
cat("run", Sys.getenv("OPENSEAT_RUN"), "\n")
