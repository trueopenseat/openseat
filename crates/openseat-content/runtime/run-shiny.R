# run-shiny.R <appdir> <socket>
# Starts a Shiny application on the instance's Unix socket. Shiny listens on
# a socket when `port` is a path that carries a `mask` attribute: the file
# mode mask the socket is made with. The mask is the one the process already
# has, so the Hub decides who may connect.
args <- commandArgs(trailingOnly = TRUE)
if (length(args) != 2) stop("openseat: usage: run-shiny.R <appdir> <socket>")
port <- structure(args[[2]], mask = Sys.umask(NA))
shiny::runApp(args[[1]], port = port, launch.browser = FALSE)
