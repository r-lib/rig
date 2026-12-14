#include <stdarg.h>
#include <stdbool.h>
#include <stdint.h>
#include <stdlib.h>

#define FORMAT_VERSION 1

/**
 * zstd level of the embedded files.
 */
#define ZSTD_LEVEL 19

/**
 * The major version rig reads.
 */
#define KNOWN_MAJOR 1

/**
 * The newest minor version of [`KNOWN_MAJOR`] rig knows about.
 */
#define KNOWN_MINOR 0

#define RPROJ_LOCK_VERSION 8

/**
 * How many of the newest versions of a package `--prefer-binary` (and
 * `prefer-binary = true` in `[tool.rig]`) considers, if not given.
 */
#define PREFER_BINARY_DEFAULT 3

#define STD_OUTPUT_HANDLE (uint32_t)-11

#define STD_ERROR_HANDLE (uint32_t)-12

typedef void *Handle;

#define INVALID_HANDLE_VALUE (Handle)-1

int rig_last_error(char *ptr, size_t size);

int rig_mode(char *ptr, size_t size);

int rig_r_root(char *ptr, size_t size);

int rig_get_default(char *ptr, size_t size);

int rig_list(char *ptr, size_t size);

int rig_list_with_versions(char *ptr, size_t size);

int rig_set_default(const char *ptr);

int rig_start_rstudio(const char *pversion, const char *pproject);

int rig_library_list(char *ptr, size_t size);

int rig_lib_set_default(const char *ptr);
