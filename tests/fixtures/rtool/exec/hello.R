#!/usr/bin/env Rscript
# A command of kind `rscript`: R's usual default packages, so `utils` is
# attached.
cat(rtool::greeting(), "\n", sep = "")
cat("library: ", .libPaths()[1], "\n", sep = "")
cat("utils attached: ", "package:utils" %in% search(), "\n", sep = "")
