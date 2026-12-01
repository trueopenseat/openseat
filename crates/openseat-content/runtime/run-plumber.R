# run-plumber.R <entrypoint> <socket>
# Starts a Plumber API on the instance's Unix socket. Plumber's own `run`
# listens on TCP only, but a router is an httpuv application, and httpuv
# listens on a socket. The interactive documentation pages that `run` adds
# are not served. The socket is made with the mask the process already has,
# so the Hub decides who may connect.
args <- commandArgs(trailingOnly = TRUE)
if (length(args) != 2) stop("openseat: usage: run-plumber.R <entrypoint> <socket>")
router <- plumber::plumb(args[[1]])
# As `run` does: the API's files are found beside the file that defines it.
setwd(dirname(args[[1]]))
server <- httpuv::startPipeServer(args[[2]], Sys.umask(NA), router)
message("Listening on domain socket ", args[[2]])
httpuv::service(Inf)
