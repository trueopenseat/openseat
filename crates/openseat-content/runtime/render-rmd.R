# render-rmd.R <input> <output directory> [<parameters file>]
# Renders one R Markdown document beside its source, in the run's working
# copy, and copies the result to the output directory: the HTML file, its
# "_files" directory when the page is not self-contained, and the files of
# the bundle the page refers to. Rendering with `output_dir` set would
# write absolute paths of the working copy into the page.
#
# With a third argument, the document is rendered with the values of its
# parameters, read from that JSON file with jsonlite. jsonlite has no
# tags, so no value is evaluated.
args <- commandArgs(trailingOnly = TRUE)
if (length(args) != 2 && length(args) != 3) {
  stop("openseat: usage: render-rmd.R <input> <output directory> [<parameters file>]")
}
input <- args[[1]]
out <- args[[2]]
if (length(args) == 3) {
  values <- jsonlite::fromJSON(args[[3]], simplifyVector = FALSE)
  html <- rmarkdown::render(input, params = values, envir = new.env())
} else {
  html <- rmarkdown::render(input, envir = new.env())
}
dir <- dirname(html)
wanted <- basename(html)
files <- paste0(tools::file_path_sans_ext(basename(html)), "_files")
if (dir.exists(file.path(dir, files))) {
  inside <- list.files(file.path(dir, files), recursive = TRUE, all.files = TRUE,
                       full.names = FALSE)
  wanted <- c(wanted, file.path(files, inside))
}
res <- rmarkdown::find_external_resources(input)
wanted <- unique(c(wanted, res$path[res$web]))
for (rel in wanted) {
  to <- file.path(out, rel)
  dir.create(dirname(to), recursive = TRUE, showWarnings = FALSE)
  if (!file.copy(file.path(dir, rel), to, overwrite = TRUE)) stop("openseat: cannot copy ", rel)
}
cat("openseat: copied", length(wanted), "files to the output\n")
