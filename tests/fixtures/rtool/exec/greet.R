#!/usr/bin/env Rapp
#| name: greet-me
#| description: Greet someone.

#| description: Who to greet.
who <- "world"

# A command of kind `rapp`: the package is attached.
cat(greeting(who), "\n", sep = "")
cat("library: ", .libPaths()[1], "\n", sep = "")
