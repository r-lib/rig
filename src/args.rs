// ------------------------------------------------------------------------
// Arguemnt parsing
// ------------------------------------------------------------------------

// crates used here need to go in build-dependencies as well !!!

use clap::{Arg, ArgGroup, ArgMatches, Command};

#[cfg(target_os = "windows")]
mod windows_arch;
#[cfg(target_os = "windows")]
use crate::windows_arch::*;

// The command help text is written in Markdown in `src/help/*.md`: the lead
// paragraph is the short summary (`about`, `ABOUT_*`) and the rest is the long
// `--help` text (`long_about`, `HELP_*`). The build script of the `rig-help`
// crate renders both to colored ANSI string constants at build time.
use rig_help::*;

// Accepted values of `--pak-version`. "rc" is deprecated: it is the same as
// "stable" now, so we still accept it, but do not advertise it in the help.
/// The repository types, see `RepoType` in `src/repos/detect.rs`.
pub const REPO_TYPES: [&str; 20] = [
    "cran",
    "ppm-cran",
    "ppm-cran-extended-offline",
    "ppm-bioc",
    "ppm-bioc-extended-offline",
    "ppm-curated-cran-external",
    "ppm-curated-bioc-external",
    "ppm-curated-cran-extended-offline",
    "ppm-curated-bioc-extended-offline",
    "ppm-mixed-cran-external",
    "ppm-mixed-cran-extended-offline",
    "ppm-other",
    "ppm-git",
    "ppm-local",
    "ppm-snapshot",
    "ppm",
    "bioc",
    "extended",
    "r-universe",
    "cran-like",
];

/// `--type` values for `rig repos add`. The Posit Package Manager types are
/// accepted, but hidden from `--help`, as they are only interesting for
/// users of a private Package Manager instance.
fn repo_type_values() -> clap::builder::PossibleValuesParser {
    clap::builder::PossibleValuesParser::new(
        REPO_TYPES
            .iter()
            .map(|t| clap::builder::PossibleValue::new(*t).hide(t.starts_with("ppm"))),
    )
}

fn pak_version_values() -> clap::builder::PossibleValuesParser {
    clap::builder::PossibleValuesParser::new([
        clap::builder::PossibleValue::new("stable"),
        clap::builder::PossibleValue::new("rc").hide(true),
        clap::builder::PossibleValue::new("devel"),
    ])
}

// The R version argument of `rig add` and `rig resolve`. Accepts `oldrel-n`
// as a synonym of `oldrel/n`, and normalizes it to `oldrel/n`, so the rest of
// the code only needs to handle one form. An arch suffix is kept, e.g.
// `oldrel-1-x86_64` is `oldrel/1-x86_64`.
fn normalize_rversion_arg(s: &str) -> Result<String, std::convert::Infallible> {
    if let Some(rest) = s.strip_prefix("oldrel-") {
        let (n, arch) = match rest.find('-') {
            Some(pos) => rest.split_at(pos),
            None => (rest, ""),
        };
        if !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()) {
            return Ok(format!("oldrel/{}{}", n, arch));
        }
    }
    Ok(s.to_string())
}

// `--exclude-newer` of the commands that solve dependencies. A plain string:
// this file is also compiled into the build script, so it cannot use
// `crate::exclude_newer` to parse it. `exclude_newer::exclude_newer_arg()` does.
// `--prefer-binary` of `rig proj init` and `rig proj import`, which write it
// into the manifest's `[tool.rig]` table instead of solving with it.
fn init_prefer_binary_arg() -> Arg {
    Arg::new("prefer-binary")
        .help(
            "Write `prefer-binary` into the [tool.rig] table of the manifest,\n\
            see `rig proj lock --prefer-binary`. Optionally give how many of\n\
            the newest versions to consider, e.g. --prefer-binary=5\n\
            (default: 3). --prefer-binary=0 writes `prefer-binary = false`.",
        )
        .long("prefer-binary")
        .num_args(0..=1)
        .require_equals(true)
        .default_missing_value("3")
        .value_parser(clap::value_parser!(usize))
        .required(false)
}

fn exclude_newer_arg() -> Arg {
    Arg::new("exclude-newer")
        .help(
            "Ignore package versions published after this date.\n\
            A date (2025-06-01), an RFC 3339 timestamp, or a span back\n\
            from today (7 days, 2 weeks, P1M). Not before 2017-10-10.",
        )
        .long("exclude-newer")
        .value_name("DATE")
        .num_args(1)
        .required(false)
}

/// `--r-version` for the `rig pkg` commands that read the repositories
/// configured for an R version. `short`: whether `-r` is free for it.
fn pkg_r_version_arg(short: bool) -> Arg {
    let arg = Arg::new("r-version")
        .help("R version whose repositories to use, instead of the default")
        .long("r-version")
        .num_args(1)
        .required(false);
    if short {
        arg.short('r')
    } else {
        arg
    }
}

/// `--with-repos` (`--index`) and `--without-repos` (`--no-index`), for the
/// `rig pkg` commands that use repositories. They only apply to the command
/// at hand, the repository setup of the R version does not change.
fn pkg_repos_args() -> [Arg; 2] {
    [
        Arg::new("with-repos")
            .help(
                "Also use these repositories, a comma-separated list of\n\
                repository names, URLs or name=URL pairs. Can be repeated.",
            )
            .long("with-repos")
            .visible_alias("index")
            .value_name("REPOS")
            .num_args(1)
            .action(clap::ArgAction::Append)
            .required(false),
        Arg::new("without-repos")
            .help(
                "Do not use these repositories, a comma-separated list, given\n\
                with '=', e.g. --without-repos=cran. Without a value, do not use\n\
                any of the configured repositories, only the ones in --with-repos.\n\
                Can be repeated.",
            )
            .long("without-repos")
            .visible_alias("no-index")
            .value_name("REPOS")
            .num_args(0..=1)
            .require_equals(true)
            .default_missing_value("ALL REPOSITORIES")
            .action(clap::ArgAction::Append)
            .required(false),
    ]
}

/// The arguments of `rig audit` and `rig pkg audit`, with the help of
/// `--library` and `--r-version`.
fn audit_args(library_help: &'static str, rversion_help: &'static str) -> Vec<Arg> {
    let mut args = vec![
        Arg::new("library")
            .help(library_help)
            .long("library")
            .short('l')
            .num_args(1)
            .required(false),
        Arg::new("r-version")
            .help(rversion_help)
            .long("r-version")
            .short('r')
            .num_args(1)
            .required(false),
    ];
    args.extend(pkg_repos_args());
    args.extend([
        exclude_newer_arg().help(
            "With --fix, only upgrade to package versions published by this\n\
            date. A date (2025-06-01), an RFC 3339 timestamp, or a span back\n\
            from today (7 days, 2 weeks, P1M). Not before 2017-10-10.",
        ),
        Arg::new("fix")
            .help("Upgrade the affected packages to the nearest version without known problems")
            .long("fix")
            .num_args(0)
            .required(false),
        Arg::new("dry-run")
            .help("With --fix, show what would be upgraded, without changing anything")
            .long("dry-run")
            .num_args(0)
            .requires("fix")
            .required(false),
        Arg::new("json")
            .help("JSON output")
            .long("json")
            .num_args(0)
            .required(false),
    ]);
    args
}

/// `--with-repos` (`--index`) and `--without-repos` (`--no-index`) of the
/// `rig proj` commands that solve. They change the project's repositories,
/// the ones in rproj.toml, for this command only.
pub(crate) fn proj_repos_args() -> [Arg; 2] {
    [
        Arg::new("with-repos")
            .help(
                "Also use these repositories, a comma-separated list of\n\
                repository names, URLs or name=URL pairs. Can be repeated.",
            )
            .long("with-repos")
            .visible_alias("index")
            .value_name("REPOS")
            .num_args(1)
            .action(clap::ArgAction::Append)
            .required(false),
        Arg::new("without-repos")
            .help(
                "Do not use these repositories, a comma-separated list, given\n\
                with '=', e.g. --without-repos=cran,bioc. Without a value, do not\n\
                use any of the project's repositories, only the ones in\n\
                --with-repos. Can be repeated.",
            )
            .long("without-repos")
            .visible_alias("no-index")
            .value_name("REPOS")
            .num_args(0..=1)
            .require_equals(true)
            .default_missing_value("ALL REPOSITORIES")
            .action(clap::ArgAction::Append)
            .required(false),
    ]
}

/// The `--json` flag of a `rig ppm` subcommand.
fn ppm_json() -> Arg {
    Arg::new("json")
        .help("JSON output")
        .long("json")
        .num_args(0)
        .required(false)
}

/// `--sysreqs` and `--no-sysreqs`, for the commands that install packages.
/// Linux only: elsewhere there are no system requirements to install.
fn sysreqs_args() -> [Arg; 2] {
    [
        Arg::new("sysreqs")
            .help(
                "Install the system packages the R packages need, even if the\n\
                sysreqs setting turns this off",
            )
            .long("sysreqs")
            .num_args(0)
            .required(false)
            .conflicts_with("no-sysreqs")
            .platform("linux"),
        Arg::new("no-sysreqs")
            .help("Do not install the system packages the R packages need")
            .long("no-sysreqs")
            .num_args(0)
            .required(false)
            .platform("linux"),
    ]
}

fn reference_mode() -> bool {
    std::env::var_os("RIG_GEN_REFERENCE").is_some()
}

trait PlatformItem {
    fn platform(self, os: &str) -> Self;
}

impl PlatformItem for Command {
    fn platform(self, os: &str) -> Self {
        if reference_mode() {
            let about = self.get_about().map(|s| s.to_string());
            let cmd = self.hide(false);
            match about {
                Some(about) => cmd.about(format!("{} {{platform:{}}}", about, os)),
                None => cmd,
            }
        } else {
            self.hide(std::env::consts::OS != os)
        }
    }
}

impl PlatformItem for Arg {
    fn platform(self, os: &str) -> Self {
        if reference_mode() {
            let help = self.get_help().map(|s| s.to_string());
            let arg = self.hide(false);
            match help {
                Some(help) => arg.help(format!("{} {{platform:{}}}", help, os)),
                None => arg,
            }
        } else {
            self.hide(std::env::consts::OS != os)
        }
    }
}

fn add_name_headers(cmd: &mut Command, path: &str) {
    // clap's default layout, minus `{about}` (moved to `before_long_help`).
    const BODY: &str = "{before-help}{usage-heading} {usage}\n\n{all-args}{after-help}";

    for sub in cmd.get_subcommands_mut() {
        let full = format!("{} {}", path, sub.get_name());
        if let Some(about) = sub.get_about() {
            // clap does not wrap the template, so put the summary on its own
            // line if `name - summary` does not fit on an 80 column screen.
            let width = full.chars().count() + about.to_string().chars().count() + 5;
            let sep = if width > 80 { " -\n    " } else { " - " };
            let template = format!(
                "\u{1b}[1m\u{1b}[34mName:\u{1b}[39m\u{1b}[22m\n  {}{}{}\n\n{}",
                full,
                sep,
                about.ansi(),
                BODY
            );
            let long = sub.get_long_about().map(|s| s.ansi().to_string());
            let mut updated = std::mem::take(sub).help_template(template);
            if let Some(long) = long {
                updated = updated.before_long_help(long);
            }
            *sub = updated;
        }
        add_name_headers(sub, &full);
    }
}

// Tag every aliased subcommand's `about` with an `{aliases:<a>,<b>}` sentinel,
// so that `website/gen-cli-reference.sh` can pick the aliases up from the
// `--help` output and document them. Only used in reference mode.
//
// Must run *after* `add_name_headers`, which bakes the `about` text into each
// subcommand's `Name:` help template; otherwise the sentinel would show up
// there as well.
fn add_alias_markers(cmd: &mut Command) {
    for sub in cmd.get_subcommands_mut() {
        let aliases: Vec<String> = sub.get_all_aliases().map(|a| a.to_string()).collect();
        if !aliases.is_empty() {
            if let Some(about) = sub.get_about().map(|s| s.to_string()) {
                let about = format!("{} {{aliases:{}}}", about, aliases.join(","));
                *sub = std::mem::take(sub).about(about);
            }
        }
        add_alias_markers(sub);
    }
}

fn cmd_rtools() -> Command {
    let cmd_rtools_ls = Command::new("list")
        .about(ABOUT_RTOOLS_LIST)
        .long_about(HELP_RTOOLS_LIST)
        .display_order(0)
        .aliases(["ls"])
        .arg(
            Arg::new("json")
                .help("JSON output")
                .long("json")
                .num_args(0)
                .required(false),
        );
    let cmd_rtools_add = Command::new("add")
        .about(ABOUT_RTOOLS_ADD)
        .long_about(HELP_RTOOLS_ADD)
        .display_order(0)
        .aliases(["install"])
        .arg(
            Arg::new("version")
                .help("Rtools version to add, e.g. '43'")
                .default_value("all"),
        )
        .arg(
            Arg::new("arch")
                .help("Architecture to install Rtools for (default: native arch).")
                .short('a')
                .long("arch")
                .required(false)
                .value_parser(["x86_64", "aarch64", "arm64"]),
        )
        .arg(
            Arg::new("json")
                .help("JSON output")
                .long("json")
                .num_args(0)
                .required(false),
        );
    let cmd_rtools_rm = Command::new("rm")
        .about(ABOUT_RTOOLS_RM)
        .long_about(HELP_RTOOLS_RM)
        .display_order(0)
        .aliases(["del", "remove", "delete"])
        .arg(
            Arg::new("version")
                .help("versions to remove")
                .action(clap::ArgAction::Append)
                .required(false),
        )
        .arg(
            Arg::new("arch")
                .help("Architecture of Rtools to remove (default: native arch).")
                .short('a')
                .long("arch")
                .required(false)
                .value_parser(["x86_64", "aarch64", "arm64"]),
        );

    Command::new("rtools")
        .about(ABOUT_RTOOLS)
        .long_about(HELP_RTOOLS)
        .display_order(0)
        .platform("windows")
        .arg_required_else_help(true)
        .subcommand(cmd_rtools_ls)
        .subcommand(cmd_rtools_add)
        .subcommand(cmd_rtools_rm)
}

fn cmd_tool() -> Command {
    let tools_arg = |help: &'static str| {
        Arg::new("tools")
            .help(help)
            .value_name("TOOL")
            .action(clap::ArgAction::Append)
    };

    let with_arg = || {
        Arg::new("with")
            .help(
                "Also install this package into the tool's library, for R package\n\
                tools. Same syntax as --from. Can be given more than once.",
            )
            .long("with")
            .value_name("PACKAGE")
            .num_args(1)
            .action(clap::ArgAction::Append)
    };
    let tool_r_version_arg = || {
        Arg::new("r-version")
            .help(
                "R version for R package tools, an installed version or alias.\n\
                Default: the default R version.",
            )
            .long("r-version")
            .value_name("VERSION")
            .num_args(1)
    };
    let startup_files_args = || {
        [
            Arg::new("startup-files")
                .help(
                    "Let R read its startup files (.Rprofile, .Renviron) as usual,\n\
                    for R package tools. By default the commands skip all\n\
                    .Rprofile files and the .Renviron of the current directory.",
                )
                .long("startup-files")
                .action(clap::ArgAction::SetTrue)
                .overrides_with("no-startup-files"),
            Arg::new("no-startup-files")
                .help("Undo --startup-files, the default")
                .long("no-startup-files")
                .action(clap::ArgAction::SetTrue)
                .overrides_with("startup-files"),
        ]
    };

    let without_path = || {
        Arg::new("without-path")
            .help(
                "Do not put the binary directory on the PATH: rig otherwise edits\n\
                the shell startup files on macOS and Linux, and the user PATH on\n\
                Windows, when it is missing.",
            )
            .long("without-path")
            .action(clap::ArgAction::SetTrue)
    };

    let cmd_tool_install = Command::new("install")
        .about(ABOUT_TOOL_INSTALL)
        .long_about(HELP_TOOL_INSTALL)
        .display_order(0)
        .aliases(["add"])
        .arg(
            tools_arg(
                "Tools to install, e.g. btw, btw@1.5.1 or bin:pandoc, groups,\n\
                e.g. @check, or the command, with --from",
            )
            .required(true),
        )
        .arg(
            Arg::new("from")
                .help(
                    "R package to install, if it is not a package of a repository,\n\
                    e.g. posit-dev/btw, url::<url> or ./path. Same references as\n\
                    `rig proj add`. The argument is then a command of the package.",
                )
                .long("from")
                .value_name("PACKAGE")
                .num_args(1),
        )
        .arg(with_arg())
        .arg(tool_r_version_arg())
        .arg(exclude_newer_arg())
        .args(startup_files_args())
        .arg(
            Arg::new("force")
                .help("Replace commands in the binary directory that rig did not install, or that belong to another tool")
                .long("force")
                .action(clap::ArgAction::SetTrue),
        )
        .arg(
            Arg::new("reinstall")
                .help("Install again, even if a matching version is installed")
                .long("reinstall")
                .action(clap::ArgAction::SetTrue),
        )
        .arg(without_path());

    let cmd_tool_uninstall = Command::new("uninstall")
        .about(ABOUT_TOOL_UNINSTALL)
        .long_about(HELP_TOOL_UNINSTALL)
        .display_order(0)
        .aliases(["rm", "remove"])
        .arg(
            tools_arg("Tools to uninstall, e.g. btw or bin:pandoc, or groups, e.g. @check")
                .required_unless_present("all"),
        )
        .arg(
            Arg::new("all")
                .help("Uninstall all tools")
                .long("all")
                .action(clap::ArgAction::SetTrue)
                .conflicts_with("tools"),
        );

    let cmd_tool_upgrade = Command::new("upgrade")
        .about(ABOUT_TOOL_UPGRADE)
        .long_about(HELP_TOOL_UPGRADE)
        .display_order(0)
        .arg(
            tools_arg("Tools to upgrade, e.g. btw or bin:pandoc, or groups, e.g. @check")
                .required_unless_present("all"),
        )
        .arg(
            Arg::new("all")
                .help("Upgrade all tools")
                .long("all")
                .action(clap::ArgAction::SetTrue)
                .conflicts_with("tools"),
        )
        .arg(without_path());

    let cmd_tool_list = Command::new("list")
        .about(ABOUT_TOOL_LIST)
        .long_about(HELP_TOOL_LIST)
        .display_order(0)
        .aliases(["ls"])
        .arg(
            Arg::new("show-paths")
                .help("Show the tool directories and the command links")
                .long("show-paths")
                .action(clap::ArgAction::SetTrue),
        )
        .arg(
            Arg::new("available")
                .help("List the external tools that rig can install, instead of the installed ones")
                .long("available")
                .action(clap::ArgAction::SetTrue)
                .conflicts_with("show-paths"),
        )
        .arg(
            Arg::new("available-versions")
                .help("List the versions of an external tool that rig can install, e.g. bin:pandoc")
                .long("available-versions")
                .value_name("TOOL")
                .num_args(1)
                .conflicts_with_all(["show-paths", "available"]),
        )
        .arg(
            Arg::new("json")
                .help("JSON output")
                .long("json")
                .action(clap::ArgAction::SetTrue),
        );

    let cmd_tool_run = Command::new("run")
        .about(ABOUT_TOOL_RUN)
        .long_about(HELP_TOOL_RUN)
        .display_order(0)
        .arg(
            Arg::new("from")
                .help(
                    "Tool or R package that has the command, if it is not named like\n\
                    the command, e.g. btw, posit-dev/btw, ./path or bin:quarto",
                )
                .long("from")
                .value_name("TOOL")
                .num_args(1),
        )
        .arg(with_arg())
        .arg(tool_r_version_arg())
        .arg(exclude_newer_arg())
        .args(startup_files_args())
        .arg(
            Arg::new("isolated")
                .help("Do not use the installed tool, run a version from the cache")
                .long("isolated")
                .action(clap::ArgAction::SetTrue),
        )
        .arg(
            Arg::new("command")
                .help("Tool to run, e.g. btw, btw@1.5.1 or bin:pandoc, or the command, with --from")
                .value_name("TOOL")
                .required(true),
        )
        .arg(
            Arg::new("args")
                .help("Arguments for the command")
                .num_args(0..)
                .trailing_var_arg(true)
                .allow_hyphen_values(true),
        );

    let cmd_tool_dir = Command::new("dir")
        .about(ABOUT_TOOL_DIR)
        .long_about(HELP_TOOL_DIR)
        .display_order(0)
        .arg(
            Arg::new("bin")
                .help("Show the directory of the command links instead")
                .long("bin")
                .action(clap::ArgAction::SetTrue),
        );

    let cmd_tool_update_shell = Command::new("update-shell")
        .about(ABOUT_TOOL_UPDATE_SHELL)
        .long_about(HELP_TOOL_UPDATE_SHELL)
        .display_order(0);

    Command::new("tool")
        .about(ABOUT_TOOL)
        .long_about(HELP_TOOL)
        .display_order(0)
        .arg_required_else_help(true)
        .subcommand(cmd_tool_install)
        .subcommand(cmd_tool_uninstall)
        .subcommand(cmd_tool_upgrade)
        .subcommand(cmd_tool_list)
        .subcommand(cmd_tool_run)
        .subcommand(cmd_tool_dir)
        .subcommand(cmd_tool_update_shell)
}

pub fn rig_app() -> Command {
    let _arch_x86_64: &'static str = "x86_64";
    let _arch_arm64: &'static str = "arm64";
    let _arch_aarch64: &'static str = "aarch64";
    let mut _default_arch: &'static str = "";
    let app_types = [
        "api",
        "shiny",
        "quarto-shiny",
        "rmd-shiny",
        "quarto-static",
        "rmd-static",
        "static",
    ];

    #[cfg(target_os = "macos")]
    {
        let proc = std::process::Command::new("arch")
            .args(["-arm64", "true"])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn();

        if let Ok(mut proc) = proc {
            let out = proc.wait();
            if let Ok(out) = out {
                if out.success() {
                    _default_arch = _arch_arm64;
                } else {
                    _default_arch = _arch_x86_64;
                }
            }
        } else {
            _default_arch = _arch_x86_64;
        }

        if _default_arch.is_empty() {
            // This runs before the logger is set up, and this file is also
            // compiled into build.rs, where `OUTPUT` does not exist, so
            // print the warning directly.
            eprintln!("Warning: Failed to detect arch, default is 'x86_64'.");
            _default_arch = _arch_x86_64;
        };
    }

    #[cfg(target_os = "windows")]
    {
        _default_arch = match get_native_arch() {
            "aarch64" => _arch_aarch64,
            _ => _arch_x86_64,
        };
    }

    let styles = clap::builder::Styles::styled()
        .header(clap::builder::styling::AnsiColor::Blue.on_default().bold())
        .usage(clap::builder::styling::AnsiColor::Blue.on_default().bold())
        .literal(clap::builder::styling::AnsiColor::Green.on_default())
        .placeholder(clap::builder::styling::AnsiColor::Cyan.on_default());

    // The `{version}` placeholder in the `Name:` line of `about.md` is filled
    // in here, so the top-level help shows the current rig version.
    let about = HELP_ABOUT.replace("{version}", clap::crate_version!());

    let mut rig = Command::new("RIG -- The R Installation Manager")
        .version(clap::crate_version!())
        .about(about)
        .styles(styles)
        .arg_required_else_help(true)
        .term_width(80);

    let cmd_default = Command::new("default")
        .about(ABOUT_DEFAULT)
        .display_order(0)
        .aliases(["switch"])
        .long_about(HELP_DEFAULT)
        .arg(
            Arg::new("version")
                .help("new default R version to set")
                .required(false),
        )
        .arg(
            Arg::new("json")
                .help("JSON output")
                .long("json")
                .num_args(0)
                .required(false),
        );

    let cmd_list = Command::new("list")
        .aliases(["ls"])
        .about(ABOUT_LIST)
        .display_order(0)
        .long_about(HELP_LIST)
        .arg(
            Arg::new("json")
                .help("JSON output")
                .long("json")
                .num_args(0)
                .required(false),
        )
        .arg(
            Arg::new("plain")
                .help("plain output, only the version names, one per line")
                .long("plain")
                .num_args(0)
                .required(false),
        );

    let mut cmd_add = Command::new("add")
        .about(ABOUT_ADD)
        .display_order(0)
        .long_about(HELP_ADD)
        .aliases(["install"]);

    cmd_add = cmd_add
        .arg(
            Arg::new("str")
                .help(
                    "R version(s) to install. On macOS and Windows a version may have an\n\
                    architecture suffix, e.g. release-x86_64.",
                )
                .value_parser(normalize_rversion_arg)
                .action(clap::ArgAction::Append)
                .num_args(1..)
                .default_value("release"),
        )
        .arg(
            Arg::new("with-repos")
                .help(
                    "Repositories to enable, in addition to the ones enabled by default.\n\
                    If --without-repos is also specified (without a value), then only these\n\
                    repositories will be enabled.",
                )
                .long("with-repos")
                .num_args(1)
                .require_equals(true)
                .required(false)
                .conflicts_with_all(["without-cran-mirror", "without-p3m"]),
        )
        .arg(
            Arg::new("without-repos")
                .help(
                    "Do not set up package repositories.\n\
                    Alternatively, specify which ones to skip, a comma-separated list,\n\
                    given with '=', e.g. --without-repos=cran.\n\
                    If --with-repos is also specified, then only the repositories in that\n\
                    argument will be enabled.",
                )
                .long("without-repos")
                .num_args(0..=1)
                .require_equals(true)
                .default_missing_value("ALL REPOSITORIES")
                .required(false)
                .conflicts_with_all(["without-cran-mirror", "without-p3m"]),
        )
        .arg(
            Arg::new("without-cran-mirror")
                .help(
                    "Do not set the cloud CRAN mirror.\n\
                    Deprecated in favor of --without-repos=cran.",
                )
                .long("without-cran-mirror")
                .num_args(0)
                .required(false)
                .conflicts_with_all(["with-repos", "without-repos"]),
        )
        .arg(
            Arg::new("without-p3m")
                .aliases(["without-rspm"])
                .help(
                    "Do not set up P3M.\n\
                    Deprecated in favor of --without-repos=p3m. \n\
                    [alias: --without-rspm]",
                )
                .long("without-p3m")
                .num_args(0)
                .required(false)
                .conflicts_with_all(["with-repos", "without-repos"]),
        )
        .arg(
            Arg::new("without-pak")
                .help("Do not install pak.")
                .long("without-pak")
                .num_args(0)
                .required(false),
        )
        .arg(
            Arg::new("pak-version")
                .help("pak version to install.")
                .long("pak-version")
                .required(false)
                .value_parser(pak_version_values())
                .default_value("stable"),
        )
        .arg(
            Arg::new("reinstall")
                .help("Reinstall, even if this R version is already installed.")
                .long("reinstall")
                .num_args(0)
                .required(false),
        )
        .arg(
            Arg::new("no-default")
                .help(
                    "Do not make this R version the default, even if no default\n\
                    R version is set yet.",
                )
                .long("no-default")
                .num_args(0)
                .required(false),
        )
        .arg(
            Arg::new("without-path")
                .help(
                    "Do not put rig's quick-link directory on the PATH (user mode):\n\
                    rig otherwise edits the shell startup files on macOS and Linux,\n\
                    and the user PATH on Windows, when it is missing.",
                )
                .long("without-path")
                .num_args(0)
                .required(false),
        )
        .arg(
            Arg::new("json")
                .help("JSON output")
                .long("json")
                .num_args(0)
                .required(false),
        );

    {
        cmd_add = cmd_add.arg(
            Arg::new("without-sysreqs")
                .help("Do not set up system requirements installation.")
                .long("without-sysreqs")
                .num_args(0)
                .required(false)
                .platform("linux"),
        );
    }

    {
        cmd_add = cmd_add.arg(
            Arg::new("without-fonts")
                .help(
                    "Do not download fallback fonts. rig still writes the\n\
                    fontconfig configuration, but R will only see the fonts\n\
                    that are already installed on the system.",
                )
                .long("without-fonts")
                .num_args(0)
                .required(false)
                .platform("linux"),
        );
    }

    {
        cmd_add = cmd_add
            .arg(
                Arg::new("without-translations")
                    .help("Do not install translations.")
                    .long("without-translations")
                    .num_args(0)
                    .required(false)
                    .platform("windows"),
            )
            .arg(
                Arg::new("with-desktop-icon")
                    .help("Install a desktop icon.")
                    .long("with-desktop-icon")
                    .num_args(0)
                    .required(false)
                    .platform("windows"),
            )
            .arg(
                Arg::new("platform")
                    .help(
                        "Install the build for this platform, instead of \
                         auto-detecting it.\nUse `linux-portable` to install \
                         a portable (glibc/musl) build.",
                    )
                    .long("platform")
                    .required(false)
                    .platform("linux"),
            );
    }

    #[cfg(target_os = "macos")]
    {
        cmd_add = cmd_add.arg(
            Arg::new("arch")
                .help("Select architecture: arm64 or x86_64")
                .short('a')
                .long("arch")
                .required(false)
                .default_value(_default_arch)
                .value_parser(["arm64", "x86_64"]),
        );
    }

    #[cfg(target_os = "windows")]
    {
        cmd_add = cmd_add.arg(
            Arg::new("arch")
                .help("Select architecture: arm64 or x86_64")
                .short('a')
                .long("arch")
                .required(false)
                .default_value(_default_arch)
                .value_parser(["x86_64", "aarch64", "arm64"]),
        );
    }

    // On Linux `--arch` is accepted (so it is defined on all platforms) but
    // using it is an error, see sc_add() in src/linux.rs.
    #[cfg(target_os = "linux")]
    {
        cmd_add = cmd_add.arg(
            Arg::new("arch")
                .help("Select architecture: arm64 or x86_64")
                .short('a')
                .long("arch")
                .required(false),
        );
    }

    let cmd_rm = Command::new("rm")
        .about(ABOUT_RM)
        .display_order(0)
        .long_about(HELP_RM)
        .aliases(["del", "remove", "delete"])
        .arg(
            Arg::new("version")
                .help("versions to remove")
                .action(clap::ArgAction::Append)
                .required(false),
        );

    let mut cmd_available = Command::new("available")
        .about(ABOUT_AVAILABLE)
        .display_order(0)
        .long_about(HELP_AVAILABLE);

    cmd_available = cmd_available
        .arg(
            Arg::new("json")
                .help("JSON output")
                .num_args(0)
                .long("json")
                .required(false),
        )
        .arg(
            Arg::new("all")
                .num_args(0)
                .help("List all available versions.")
                .long("all")
                .required(false),
        )
        .arg(
            Arg::new("platform")
                .help("Use this platform, instead of auto-detecting it.")
                .long("platform")
                .required(false),
        )
        .arg(
            Arg::new("list-distros")
                .help("List supported Linux distributions instead of R versions.")
                .long("list-distros")
                .num_args(0)
                .required(false)
                .conflicts_with("list-rtools-versions"),
        )
        .arg(
            Arg::new("list-rtools-versions")
                .help("List available Rtools versions instead of R versions.")
                .long("list-rtools-versions")
                .num_args(0)
                .required(false)
                .conflicts_with("list-distros"),
        );

    #[cfg(target_os = "linux")]
    {
        cmd_available = cmd_available.arg(
            Arg::new("arch")
                .help("Use this architecture, instead of auto-detecting it.")
                .short('a')
                .long("arch")
                .required(false)
                .value_parser(clap::value_parser!(String)),
        );
    }

    #[cfg(target_os = "macos")]
    {
        cmd_available = cmd_available.arg(
            Arg::new("arch")
                .help("Select architecture: arm64 or x86_64")
                .short('a')
                .long("arch")
                .required(false)
                .default_value(_default_arch)
                .value_parser(["arm64", "aarch64", "x86_64"]),
        );
    }

    #[cfg(target_os = "windows")]
    {
        cmd_available = cmd_available.arg(
            Arg::new("arch")
                .help("Select architecture: arm64 or x86_64")
                .short('a')
                .long("arch")
                .required(false)
                .default_value(_default_arch)
                .value_parser(["x86_64", "aarch64", "arm64"]),
        );
    }

    let cmd_self_update = Command::new("update")
        .about(ABOUT_SELF_UPDATE)
        .long_about(HELP_SELF_UPDATE)
        .display_order(0)
        .arg(
            Arg::new("dry-run")
                .help("Check for a new version without downloading or installing it")
                .long("dry-run")
                .num_args(0)
                .required(false),
        )
        .arg(
            Arg::new("pre-release")
                .help("Include pre-releases when looking for the latest version")
                .long("pre-release")
                .num_args(0)
                .required(false),
        )
        .arg(
            Arg::new("nightly")
                .help("Update to the latest nightly development build")
                .long("nightly")
                .num_args(0)
                .required(false)
                .conflicts_with("pre-release"),
        );

    let cmd_self_uninstall = Command::new("uninstall")
        .about(ABOUT_SELF_UNINSTALL)
        .long_about(HELP_SELF_UNINSTALL)
        .display_order(0)
        .arg(
            Arg::new("dry-run")
                .help("Show what would be removed, without removing anything")
                .long("dry-run")
                .num_args(0)
                .required(false),
        )
        .arg(
            Arg::new("force")
                .help("Actually remove rig, instead of just showing what would be removed")
                .long("force")
                .num_args(0)
                .required(false),
        );

    let cmd_self = Command::new("self")
        .about(ABOUT_SELF)
        .long_about(HELP_SELF)
        .display_order(0)
        .arg_required_else_help(true)
        .subcommand(cmd_self_update)
        .subcommand(cmd_self_uninstall);

    let mut cmd_system = Command::new("system")
        .about(ABOUT_SYSTEM)
        .long_about(HELP_SYSTEM)
        .display_order(0)
        .arg_required_else_help(true);

    let cmd_system_links = Command::new("make-links")
        .about(ABOUT_SYSTEM_MAKE_LINKS)
        .display_order(0)
        .long_about(HELP_SYSTEM_MAKE_LINKS);

    let cmd_system_fix_aliases = Command::new("fix-aliases")
        .about(ABOUT_SYSTEM_FIX_ALIASES)
        .display_order(0)
        .long_about(HELP_SYSTEM_FIX_ALIASES);

    let cmd_system_lib = Command::new("setup-user-lib")
        .about(ABOUT_SYSTEM_SETUP_USER_LIB)
        .long_about(HELP_SYSTEM_SETUP_USER_LIB)
        .display_order(0)
        .aliases(["create-lib"])
        .arg(
            Arg::new("version")
                .help("R versions (default: all)")
                .required(false)
                .action(clap::ArgAction::Append),
        );

    let cmd_system_pak = Command::new("add-pak")
        .about(ABOUT_SYSTEM_ADD_PAK)
        .long_about(HELP_SYSTEM_ADD_PAK)
        .display_order(0)
        .arg(
            Arg::new("devel")
                .help("Install the development version of pak (deprecated)")
                .long("devel")
                .num_args(0)
                .required(false),
        )
        .arg(
            Arg::new("pak-version")
                .help("pak version to install.")
                .long("pak-version")
                .required(false)
                .value_parser(pak_version_values())
                .default_value("stable"),
        )
        .arg(
            Arg::new("all")
                .help("Install pak for all R versions")
                .long("all")
                .num_args(0)
                .required(false),
        )
        .arg(
            Arg::new("version")
                .help("R versions to install/update pak for")
                .required(false)
                .action(clap::ArgAction::Append),
        );

    {
        // `clean-registry`, `update-rtools40`, `rtools`, `fix-r-alias` and
        // `script-assoc` are real commands on Windows, but hidden no-ops on
        // macOS and Linux, so that they are always available (e.g. in
        // scripts).
        let cmd_system_cleanreg = Command::new("clean-registry")
            .about(ABOUT_SYSTEM_CLEAN_REGISTRY)
            .display_order(0)
            .platform("windows")
            .long_about(HELP_SYSTEM_CLEAN_REGISTRY);
        cmd_system = cmd_system.subcommand(cmd_system_cleanreg);

        let cmd_system_update_rtools40 = Command::new("update-rtools40")
            .about(ABOUT_SYSTEM_UPDATE_RTOOLS40)
            .display_order(0)
            .platform("windows")
            .long_about(HELP_SYSTEM_UPDATE_RTOOLS40);
        cmd_system = cmd_system.subcommand(cmd_system_update_rtools40);

        // `rtools` is also available as a top-level command (`rig rtools`);
        // the `rig system rtools` form is kept for backwards compatibility,
        // but always hidden.
        let cmd_system_rtools = cmd_rtools().hide(true);
        cmd_system = cmd_system.subcommand(cmd_system_rtools);

        let cmd_system_fix_r_alias = Command::new("fix-r-alias")
            .about(ABOUT_SYSTEM_FIX_R_ALIAS)
            .display_order(0)
            .platform("windows")
            .long_about(HELP_SYSTEM_FIX_R_ALIAS)
            .arg(
                Arg::new("undo")
                    .help("Remove the block rig added to the PowerShell profile(s).")
                    .long("undo")
                    .num_args(0)
                    .required(false),
            );
        cmd_system = cmd_system.subcommand(cmd_system_fix_r_alias);

        let cmd_system_script_assoc = Command::new("script-assoc")
            .about(ABOUT_SYSTEM_SCRIPT_ASSOC)
            .display_order(0)
            .platform("windows")
            .long_about(HELP_SYSTEM_SCRIPT_ASSOC)
            .arg(
                Arg::new("undo")
                    .help("Remove the association, and restore the previous one.")
                    .long("undo")
                    .num_args(0)
                    .required(false),
            );
        cmd_system = cmd_system.subcommand(cmd_system_script_assoc);
    }

    {
        // `make-orthogonal` is a real command on macOS, but a hidden no-op on
        // Windows and Linux, so that it is always available (e.g. in scripts).
        let cmd_system_ortho = Command::new("make-orthogonal")
            .about(ABOUT_SYSTEM_MAKE_ORTHOGONAL)
            .long_about(HELP_SYSTEM_MAKE_ORTHOGONAL)
            .display_order(0)
            .platform("macos")
            .arg(
                Arg::new("version")
                    .help("R versions to update (default: all)")
                    .required(false)
                    .action(clap::ArgAction::Append),
            );
        cmd_system = cmd_system.subcommand(cmd_system_ortho);

        // `fix-permissions` is a real command on macOS, but a hidden no-op on
        // Windows and Linux, so that it is always available (e.g. in scripts).
        let cmd_system_rights = Command::new("fix-permissions")
            .about(ABOUT_SYSTEM_FIX_PERMISSIONS)
            .long_about(HELP_SYSTEM_FIX_PERMISSIONS)
            .display_order(0)
            .platform("macos")
            .arg(
                Arg::new("version")
                    .help("R versions to update (default: all)")
                    .required(false)
                    .action(clap::ArgAction::Append),
            );
        cmd_system = cmd_system.subcommand(cmd_system_rights);

        // The following are real commands on macOS, but hidden no-ops on
        // Windows and Linux, so that they are always available (e.g. in
        // scripts).
        let cmd_system_noopenmp = Command::new("no-openmp")
            .about(ABOUT_SYSTEM_NO_OPENMP)
            .long_about(HELP_SYSTEM_NO_OPENMP)
            .display_order(0)
            .platform("macos")
            .arg(
                Arg::new("version")
                    .help("R versions to update (default: all)")
                    .required(false)
                    .action(clap::ArgAction::Append),
            );

        let cmd_system_allow_debugger = Command::new("allow-debugger")
            .about(ABOUT_SYSTEM_ALLOW_DEBUGGER)
            .long_about(HELP_SYSTEM_ALLOW_DEBUGGER)
            .display_order(0)
            .platform("macos")
            .arg(
                Arg::new("all")
                    .help("Update all R versions")
                    .long("all")
                    .num_args(0)
                    .required(false),
            )
            .arg(
                Arg::new("version")
                    .help("R versions to update (default is the default R version)")
                    .required(false)
                    .action(clap::ArgAction::Append),
            );

        let cmd_system_allow_debugger_rstudio = Command::new("allow-debugger-rstudio")
            .about(ABOUT_SYSTEM_ALLOW_DEBUGGER_RSTUDIO)
            .display_order(0)
            .platform("macos")
            .long_about(HELP_SYSTEM_ALLOW_DEBUGGER_RSTUDIO);

        let cmd_system_allow_core_dumps = Command::new("allow-core-dumps")
            .about(ABOUT_SYSTEM_ALLOW_CORE_DUMPS)
            .long_about(HELP_SYSTEM_ALLOW_CORE_DUMPS)
            .display_order(0)
            .platform("macos")
            .arg(
                Arg::new("all")
                    .help("Update all R versions")
                    .long("all")
                    .num_args(0)
                    .required(false),
            )
            .arg(
                Arg::new("version")
                    .help("R versions to update (default is the default R version)")
                    .required(false)
                    .action(clap::ArgAction::Append),
            );

        let cmd_system_blas_status = Command::new("status")
            .about(ABOUT_SYSTEM_BLAS_STATUS)
            .long_about(HELP_SYSTEM_BLAS_STATUS)
            .display_order(0)
            .arg(
                Arg::new("version")
                    .help("R versions to check (default: all)")
                    .required(false)
                    .action(clap::ArgAction::Append),
            );

        let cmd_system_blas_set = Command::new("set")
            .about(ABOUT_SYSTEM_BLAS_SET)
            .long_about(HELP_SYSTEM_BLAS_SET)
            .display_order(0)
            .arg(
                Arg::new("blas")
                    .help("BLAS library to use")
                    .required(true)
                    .value_parser(["reference", "accelerate"]),
            )
            .arg(
                Arg::new("version")
                    .help("R versions to update (default: all)")
                    .required(false)
                    .action(clap::ArgAction::Append),
            );

        let cmd_system_blas = Command::new("blas")
            .about(ABOUT_SYSTEM_BLAS)
            .long_about(HELP_SYSTEM_BLAS)
            .display_order(0)
            .platform("macos")
            .arg_required_else_help(true)
            .subcommand(cmd_system_blas_status)
            .subcommand(cmd_system_blas_set);

        cmd_system = cmd_system
            .subcommand(cmd_system_noopenmp)
            .subcommand(cmd_system_allow_debugger)
            .subcommand(cmd_system_allow_debugger_rstudio)
            .subcommand(cmd_system_allow_core_dumps)
            .subcommand(cmd_system_blas);
    }

    {
        let cmd_system_forget = Command::new("forget")
            .about(ABOUT_SYSTEM_FORGET)
            .display_order(0)
            .platform("macos")
            .long_about(HELP_SYSTEM_FORGET);

        cmd_system = cmd_system.subcommand(cmd_system_forget);
    }

    {
        let cmd_system_update_certs = Command::new("update-certs")
            .about(ABOUT_SYSTEM_UPDATE_CERTS)
            .long_about(HELP_SYSTEM_UPDATE_CERTS)
            .display_order(0)
            .platform("linux");
        cmd_system = cmd_system.subcommand(cmd_system_update_certs);
    }

    {
        let cmd_system_user_mode = Command::new("user-mode")
            .about(ABOUT_SYSTEM_USER_MODE)
            .long_about(HELP_SYSTEM_USER_MODE)
            .display_order(0)
            .arg(
                Arg::new("no-reinstall")
                    .help("Do not reinstall admin-mode R versions in user mode.")
                    .long("no-reinstall")
                    .num_args(0)
                    .required(false),
            )
            .arg(
                Arg::new("keep-install")
                    .help("Keep the admin-mode R installations, do not remove them.")
                    .long("keep-install")
                    .num_args(0)
                    .required(false),
            )
            .arg(
                Arg::new("keep-links")
                    .help("Keep the admin-mode quick links, do not remove them.")
                    .long("keep-links")
                    .num_args(0)
                    .required(false),
            )
            // The global --user/--admin flags are irrelevant and confusing here,
            // so override them with hidden versions to keep them out of the help.
            .arg(
                Arg::new("user")
                    .long("user")
                    .global(false)
                    .action(clap::ArgAction::SetTrue)
                    .hide(true),
            )
            .arg(
                Arg::new("admin")
                    .long("admin")
                    .global(false)
                    .action(clap::ArgAction::SetTrue)
                    .hide(true),
            );

        let cmd_system_clean_admin_r = Command::new("clean-admin-r")
            .about(ABOUT_SYSTEM_CLEAN_ADMIN_R)
            .long_about(HELP_SYSTEM_CLEAN_ADMIN_R)
            .display_order(0)
            .hide(true)
            .arg(
                Arg::new("keep-install")
                    .long("keep-install")
                    .num_args(0)
                    .required(false),
            )
            .arg(
                Arg::new("keep-links")
                    .long("keep-links")
                    .num_args(0)
                    .required(false),
            );

        cmd_system = cmd_system
            .subcommand(cmd_system_user_mode)
            .subcommand(cmd_system_clean_admin_r);
    }

    let cmd_system_detect_platform = Command::new("detect-platform")
        .about(ABOUT_SYSTEM_DETECT_PLATFORM)
        .long_about(HELP_SYSTEM_DETECT_PLATFORM)
        .display_order(0)
        .arg(
            Arg::new("json")
                .help("JSON output")
                .long("json")
                .num_args(0)
                .required(false),
        );

    cmd_system = cmd_system.subcommand(cmd_system_detect_platform);

    // Each of these prints a single directory, as a bare path, for use in
    // scripts. They are mutually exclusive (see the `dir` group below), and
    // `--rtools` is hidden off Windows, where there is no Rtools.
    fn dir_arg(name: &'static str, help: &'static str) -> Arg {
        Arg::new(name)
            .help(help)
            .long(name)
            .num_args(0)
            .required(false)
    }

    let cmd_system_dirs = Command::new("dirs")
        .about(ABOUT_SYSTEM_DIRS)
        .long_about(HELP_SYSTEM_DIRS)
        .display_order(0)
        .arg(
            Arg::new("json")
                .help("JSON output")
                .long("json")
                .num_args(0)
                .required(false),
        )
        .arg(dir_arg("r", "Print the R installation root only."))
        .arg(dir_arg("rtools", "Print the Rtools installation root only.").platform("windows"))
        .arg(dir_arg("binary", "Print the quick link directory only."))
        .arg(dir_arg(
            "app-data",
            "Print rig's application data directory only.",
        ))
        .arg(dir_arg("data", "Print rig's data directory only."))
        .arg(dir_arg("fonts", "Print the fontconfig directory only.").platform("linux"))
        .arg(dir_arg("cache", "Print rig's cache directory only."))
        .arg(dir_arg(
            "download",
            "Print rig's installer download directory only.",
        ))
        .arg(dir_arg("log", "Print rig's log directory only.").alias("logs"))
        .arg(dir_arg(
            "library-root",
            "Print the centralized `rig proj` library root only.",
        ))
        .group(ArgGroup::new("dir").args([
            "r",
            "rtools",
            "binary",
            "app-data",
            "data",
            "fonts",
            "cache",
            "download",
            "log",
            "library-root",
        ]))
        // `--arch` only changes the answer on Windows, where the admin mode R
        // installation root is architecture dependent, so it is hidden
        // elsewhere. It is still defined on every platform, so that scripts do
        // not break, and it must not have a default value: `_default_arch` is
        // empty on Linux and would fail the value parser. (This is why
        // `rig add --arch` and `rig available --arch` need a `#[cfg]` block and
        // this one does not.)
        .arg(
            Arg::new("arch")
                .help("Architecture of the R installation root (default: native arch).")
                .short('a')
                .long("arch")
                .required(false)
                .value_parser(["x86_64", "aarch64", "arm64"])
                .platform("windows"),
        );

    cmd_system = cmd_system.subcommand(cmd_system_dirs);

    cmd_system = cmd_system
        .subcommand(cmd_system_links)
        .subcommand(cmd_system_fix_aliases)
        .subcommand(cmd_system_lib)
        .subcommand(cmd_system_pak);

    let mut cmd_resolve = Command::new("resolve")
        .about(ABOUT_RESOLVE)
        .display_order(0)
        .long_about(HELP_RESOLVE);

    cmd_resolve = cmd_resolve
        .arg(
            Arg::new("str")
                .help("symbolic version string to resolve")
                .value_parser(normalize_rversion_arg)
                .required(true),
        )
        .arg(
            Arg::new("json")
                .help("JSON output")
                .long("json")
                .num_args(0)
                .required(false),
        )
        .arg(
            Arg::new("platform")
                .help("Use this platform, instead of auto-detecting it.")
                .long("platform")
                .required(false),
        );

    #[cfg(target_os = "linux")]
    {
        cmd_resolve = cmd_resolve.arg(
            Arg::new("arch")
                .help("Use this architecture, instead of auto-detecting it.")
                .short('a')
                .long("arch")
                .required(false)
                .value_parser(clap::value_parser!(String)),
        );
    }

    #[cfg(target_os = "macos")]
    {
        cmd_resolve = cmd_resolve.arg(
            Arg::new("arch")
                .help("Select architecture: arm64 or x86_64")
                .short('a')
                .long("arch")
                .required(false)
                .default_value(_default_arch)
                .value_parser(["arm64", "x86_64"]),
        );
    }

    #[cfg(target_os = "windows")]
    {
        cmd_resolve = cmd_resolve.arg(
            Arg::new("arch")
                .help("Select architecture: arm64 or x86_64")
                .short('a')
                .long("arch")
                .required(false)
                .default_value(_default_arch)
                .value_parser(["x86_64", "aarch64", "arm64"]),
        );
    }

    let mut cmd_rstudio = Command::new("rstudio")
        .about(ABOUT_RSTUDIO)
        .display_order(0)
        .long_about(HELP_RSTUDIO);

    cmd_rstudio = cmd_rstudio
        .arg(
            Arg::new("version")
                .help("R version to start")
                .required(false),
        )
        .arg(
            Arg::new("project-file")
                .help("RStudio project file (.Rproj) to open")
                .required(false),
        );

    cmd_rstudio = cmd_rstudio.arg(
        Arg::new("config-path")
            .help("Do not start RStudio, only print the path of the RStudio config directory")
            .long("config-path")
            .required(false)
            .num_args(0),
    );

    let cmd_library = Command::new("library")
        .about(ABOUT_LIBRARY)
        .display_order(0)
        .long_about(HELP_LIBRARY)
        .aliases(["lib"])
        .arg_required_else_help(true)
        .arg(
            Arg::new("json")
                .help("JSON output")
                .long("json")
                .num_args(0)
                .required(false),
        )
        .subcommand(
            Command::new("list")
                .aliases(["ls"])
                .about(ABOUT_LIBRARY_LIST)
                .long_about(HELP_LIBRARY_LIST)
                .display_order(0)
                .arg(
                    Arg::new("json")
                        .help("JSON output")
                        .long("json")
                        .num_args(0)
                        .required(false),
                )
                .arg(
                    Arg::new("r-version")
                        .help("R version to operate on, instead of the default")
                        .long("r-version")
                        .short('r')
                        .num_args(1)
                        .required(false),
                ),
        )
        .subcommand(
            Command::new("add")
                .about(ABOUT_LIBRARY_ADD)
                .long_about(HELP_LIBRARY_ADD)
                .display_order(0)
                .arg(
                    Arg::new("lib-name")
                        .help("name of new library")
                        .required(true),
                )
                .arg(
                    Arg::new("r-version")
                        .help("R version to operate on, instead of the default")
                        .long("r-version")
                        .short('r')
                        .num_args(1)
                        .required(false),
                ),
        )
        .subcommand(
            Command::new("rm")
                .about(ABOUT_LIBRARY_RM)
                .long_about(HELP_LIBRARY_RM)
                .display_order(0)
                .arg(
                    Arg::new("lib-name")
                        .help("name of library to remove")
                        .required(true),
                )
                .arg(
                    Arg::new("r-version")
                        .help("R version to operate on, instead of the default")
                        .long("r-version")
                        .short('r')
                        .num_args(1)
                        .required(false),
                ),
        )
        .subcommand(
            Command::new("default")
                .about(ABOUT_LIBRARY_DEFAULT)
                .long_about(HELP_LIBRARY_DEFAULT)
                .display_order(0)
                .arg(
                    Arg::new("lib-name")
                        .help("library name to set as default")
                        .required(false),
                )
                .arg(
                    Arg::new("json")
                        .help("JSON output")
                        .long("json")
                        .num_args(0)
                        .required(false),
                )
                .arg(
                    Arg::new("r-version")
                        .help("R version to operate on, instead of the default")
                        .long("r-version")
                        .short('r')
                        .num_args(1)
                        .required(false),
                ),
        );

    let cmd_cache = Command::new("cache")
        .about(ABOUT_CACHE)
        .display_order(0)
        .long_about(HELP_CACHE)
        .arg_required_else_help(true)
        .subcommand(
            Command::new("info")
                .about(ABOUT_CACHE_INFO)
                .long_about(HELP_CACHE_INFO)
                .display_order(0)
                .arg(
                    Arg::new("json")
                        .help("JSON output")
                        .long("json")
                        .num_args(0)
                        .required(false),
                ),
        )
        .subcommand(
            Command::new("clean")
                .about(ABOUT_CACHE_CLEAN)
                .long_about(HELP_CACHE_CLEAN)
                .display_order(0)
                .arg(
                    Arg::new("category")
                        .help("Only delete this category of cached files")
                        .long("category")
                        .required(false)
                        .value_parser([
                            "built",
                            "packages",
                            "metadata",
                            "p3m",
                            "git-mirrors",
                            "url-pkgs",
                            "scripts",
                            "tools",
                            "locks",
                        ]),
                ),
        );

    {
        let cmd_config = Command::new("config")
            .about(ABOUT_CONFIG)
            .long_about(HELP_CONFIG)
            .display_order(0)
            .arg_required_else_help(true)
            .subcommand(
                Command::new("config-file-path")
                    .about(ABOUT_CONFIG_CONFIG_FILE_PATH)
                    .long_about(HELP_CONFIG_CONFIG_FILE_PATH)
                    .display_order(0),
            )
            .subcommand(
                Command::new("list")
                    .about(ABOUT_CONFIG_LIST)
                    .long_about(HELP_CONFIG_LIST)
                    .display_order(0)
                    .arg(
                        Arg::new("json")
                            .help("JSON output")
                            .long("json")
                            .num_args(0)
                            .required(false),
                    ),
            )
            .subcommand(
                Command::new("get")
                    .about(ABOUT_CONFIG_GET)
                    .long_about(HELP_CONFIG_GET)
                    .display_order(0)
                    .arg(Arg::new("key").help("config key to get").required(true))
                    .arg(
                        Arg::new("json")
                            .help("JSON output")
                            .long("json")
                            .num_args(0)
                            .required(false),
                    ),
            )
            .subcommand(
                Command::new("set")
                    .about(ABOUT_CONFIG_SET)
                    .long_about(HELP_CONFIG_SET)
                    .display_order(0)
                    .arg(
                        Arg::new("keyvalue")
                            .help("key=value pair to set")
                            .required(true),
                    ),
            )
            .subcommand(
                Command::new("delete")
                    .aliases(["rm", "del", "remove"])
                    .about(ABOUT_CONFIG_DELETE)
                    .long_about(HELP_CONFIG_DELETE)
                    .display_order(0)
                    .arg(Arg::new("key").help("config key to delete").required(true)),
            );
        rig = rig.subcommand(cmd_config);
    }

    let cmd_run = Command::new("run")
        .about(ABOUT_RUN)
        .display_order(0)
        .long_about(HELP_RUN)
        .arg(
            Arg::new("r-version")
                .help("R version to use")
                .short('r')
                .long("r-version")
                .required(false),
        )
        .arg(
            Arg::new("no-project")
                .help("Ignore the project environment, use the default R version")
                .long("no-project")
                .action(clap::ArgAction::SetTrue)
                .required(false),
        )
        .arg(
            Arg::new("app-type")
                .help("Explicitly specify app type to run")
                .short('t')
                .long("app-type")
                .required(false)
                .value_parser(app_types)
                .conflicts_with("eval")
                .conflicts_with("script"),
        )
        .arg(
            Arg::new("dry-run")
                .help("Show the command, but do not run it")
                .long("dry-run")
                .required(false)
                .action(clap::ArgAction::SetTrue),
        )
        .arg(
            Arg::new("startup")
                .help("Print R startup message")
                .long("startup")
                .action(clap::ArgAction::SetTrue)
                .required(false),
        )
        .arg(
            Arg::new("no-startup")
                .help("Do not print R startup message")
                .long("no-startup")
                .action(clap::ArgAction::SetTrue)
                .required(false)
                .conflicts_with("startup"),
        )
        .arg(
            Arg::new("echo")
                .help("Print input to R")
                .long("echo")
                .action(clap::ArgAction::SetTrue)
                .required(false),
        )
        .arg(
            Arg::new("no-echo")
                .help("Do not print input to R")
                .long("no-echo")
                .action(clap::ArgAction::SetTrue)
                .required(false)
                .conflicts_with("echo"),
        )
        .arg(
            Arg::new("eval")
                .help("R expression to evaluate")
                .short('e')
                .long("eval")
                .num_args(1)
                .required(false),
        )
        .arg(
            Arg::new("script")
                .help("R script file to run")
                .short('f')
                .long("script")
                .num_args(1)
                .required(false)
                .conflicts_with("eval"),
        )
        .arg(
            Arg::new("cmd")
                .help("Run `R CMD <command>` with the trailing arguments")
                .long("cmd")
                .action(clap::ArgAction::SetTrue)
                .required(false)
                .conflicts_with_all([
                    "eval",
                    "script",
                    "app-type",
                    "startup",
                    "no-startup",
                    "echo",
                    "no-echo",
                ]),
        )
        .arg(
            Arg::new("list")
                .help("List the scripts the project declares")
                .long("list")
                .action(clap::ArgAction::SetTrue)
                .required(false)
                .conflicts_with_all(["eval", "script", "cmd", "app-type", "command"]),
        )
        .arg(
            Arg::new("json")
                .help("JSON output")
                .long("json")
                .action(clap::ArgAction::SetTrue)
                .required(false),
        )
        .arg(
            Arg::new("activate")
                .help("Put the selected R version on PATH for the subprocess")
                .long("activate")
                .action(clap::ArgAction::SetTrue)
                .required(false),
        )
        .arg(
            Arg::new("shell")
                .help("Run a shell instead of R, with the selected R version on PATH")
                .long("shell")
                .action(clap::ArgAction::SetTrue)
                .required(false)
                .conflicts_with_all(["eval", "script", "cmd", "list", "app-type", "command"]),
        )
        .arg(
            Arg::new("rscript")
                .help("Run with Rscript instead of R, e.g. for scripts")
                .long("rscript")
                .action(clap::ArgAction::SetTrue)
                .required(false)
                .conflicts_with_all(["cmd", "shell"]),
        )
        .arg(
            Arg::new("upgrade")
                .help(
                    "Re-resolve every dependency of a script with a `# /// script`\n\
                    block, instead of keeping the versions its environment has",
                )
                .long("upgrade")
                .short('U')
                .action(clap::ArgAction::SetTrue)
                .required(false)
                .conflicts_with_all(["eval", "cmd", "list", "shell", "app-type"]),
        )
        .arg(
            Arg::new("upgrade-package")
                .help(
                    "Upgrade only these packages in the environment of a script\n\
                    with a `# /// script` block. As <package> or\n\
                    <package>@<version>. Comma-separated, and can be repeated.",
                )
                .long("upgrade-package")
                .short('P')
                .value_name("PACKAGE")
                .num_args(1)
                .value_delimiter(',')
                .action(clap::ArgAction::Append)
                .required(false)
                .conflicts_with_all(["upgrade", "eval", "cmd", "list", "shell", "app-type"]),
        )
        .arg(
            Arg::new("locked")
                .help(
                    "Fail if the lock file of a script (<script>.lock) does not fit\n\
                    its `# /// script` block, instead of updating the lock file",
                )
                .long("locked")
                .action(clap::ArgAction::SetTrue)
                .required(false)
                .conflicts_with_all([
                    "upgrade",
                    "upgrade-package",
                    "eval",
                    "cmd",
                    "list",
                    "shell",
                    "app-type",
                ]),
        )
        .arg(
            Arg::new("command")
                .help("R script, project script name, project or R CMD command to run, with parameters")
                .required(false)
                .action(clap::ArgAction::Append),
        );

    let cmd_proj = Command::new("proj")
        .about(ABOUT_PROJ)
        .display_order(0)
        .long_about(HELP_PROJ)
        .arg_required_else_help(true)
        .arg(
            Arg::new("json")
                .help("JSON output")
                .long("json")
                .num_args(0)
                .required(false),
        )
        .subcommand(
            Command::new("init")
                .about(ABOUT_PROJ_INIT)
                .long_about(HELP_PROJ_INIT)
                .display_order(0)
                .arg(
                    Arg::new("force")
                        .help("Overwrite existing project files")
                        .long("force")
                        .short('f')
                        .num_args(0)
                        .required(false),
                )
                .arg(
                    Arg::new("r-version")
                        .help("R version of the project (default: the default R version, or the current R release)")
                        .long("r-version")
                        .short('r')
                        .num_args(1)
                        .required(false),
                )
                .arg(
                    Arg::new("script")
                        .help("Create the inline metadata block of this R script, instead of a project")
                        .long("script")
                        .value_name("SCRIPT")
                        .num_args(1)
                        .required(false),
                )
                .arg(
                    Arg::new("scan")
                        .help("Add the packages that the files in the directory use as dependencies")
                        .long("scan")
                        .num_args(0)
                        .required(false)
                        .conflicts_with("script"),
                )
                .arg(
                    Arg::new("scan-exclude")
                        .help("With --scan, skip files matching this glob pattern, e.g. 'data-raw/**'.\nIt is saved in rproj.toml. Can be repeated.")
                        .long("scan-exclude")
                        .value_name("GLOB")
                        .num_args(1)
                        .action(clap::ArgAction::Append)
                        .required(false)
                        .requires("scan"),
                )
                .arg(init_prefer_binary_arg()),
        )
        .subcommand(
            Command::new("import")
                .about(ABOUT_PROJ_IMPORT)
                .long_about(HELP_PROJ_IMPORT)
                .display_order(0)
                .arg(
                    Arg::new("input")
                        .help("DESCRIPTION file to import (e.g. DESCRIPTION)")
                        .long("input")
                        .short('i')
                        .num_args(1)
                        .required(false),
                )
                .arg(
                    Arg::new("dependencies")
                        .help("Only merge dependencies, not metadata (the old behavior)")
                        .long("dependencies")
                        .action(clap::ArgAction::SetTrue),
                )
                .arg(
                    Arg::new("keep-description")
                        .help("Do not rewrite DESCRIPTION from the new rproj.toml")
                        .long("keep-description")
                        .action(clap::ArgAction::SetTrue),
                )
                .arg(
                    Arg::new("force")
                        .help("Overwrite existing project files")
                        .long("force")
                        .short('f')
                        .num_args(0)
                        .required(false),
                )
                .arg(
                    Arg::new("r-version")
                        .help("R version of the project (default: the version the DESCRIPTION file requires, the default R version, or the current R release)")
                        .long("r-version")
                        .short('r')
                        .num_args(1)
                        .required(false),
                )
                .arg(init_prefer_binary_arg()),
        )
        .subcommand(
            Command::new("export")
                .about(ABOUT_PROJ_EXPORT)
                .long_about(HELP_PROJ_EXPORT)
                .display_order(0)
                .arg(
                    Arg::new("output")
                        .help("Output file to write (e.g. DESCRIPTION)")
                        .long("output")
                        .short('o')
                        .num_args(1)
                        .required(false),
                )
                .arg(
                    Arg::new("force")
                        .help("Overwrite the output file if it already exists")
                        .long("force")
                        .short('f')
                        .num_args(0)
                        .required(false),
                ),
        )
        .subcommand(
            Command::new("add")
                .about(ABOUT_PROJ_ADD)
                .long_about(HELP_PROJ_ADD)
                .display_order(0)
                .arg(
                    Arg::new("package")
                        .help(
                            "Packages to add, as <package> or <package>@<version>,\n\
                            e.g. dplyr or 'dplyr@>= 1.1.0'",
                        )
                        .value_name("PACKAGE")
                        .required(true)
                        .num_args(1..),
                )
                .arg(
                    Arg::new("dev")
                        .help("Add as a dev (development) dependency")
                        .long("dev")
                        .num_args(0)
                        .required(false)
                        .conflicts_with("script"),
                )
                .arg(
                    Arg::new("script")
                        .help("Add the packages to the inline metadata of this R script, instead of rproj.toml")
                        .long("script")
                        .value_name("SCRIPT")
                        .num_args(1)
                        .required(false),
                )
                .arg(
                    Arg::new("no-lock")
                        .help("Only update rproj.toml, do not update rproj.lock")
                        .long("no-lock")
                        .num_args(0)
                        .required(false),
                )
                .arg(
                    Arg::new("no-sync")
                        .help("Do not install the added packages")
                        .long("no-sync")
                        .num_args(0)
                        .required(false)
                        .conflicts_with("no-lock"),
                )
                .arg(
                    Arg::new("with-repos")
                        .help(
                            "Add the packages from this repository: a repository\n\
                            name, URL or name=URL pair. A new repository is added\n\
                            to rproj.toml, and the packages are pinned to the first\n\
                            one. Comma-separated, and can be repeated.",
                        )
                        .long("with-repos")
                        .visible_alias("index")
                        .value_name("REPOS")
                        .num_args(1)
                        .action(clap::ArgAction::Append)
                        .required(false),
                ),
        )
        .subcommand(
            Command::new("remove")
                .aliases(["rm"])
                .about(ABOUT_PROJ_REMOVE)
                .long_about(HELP_PROJ_REMOVE)
                .display_order(0)
                .arg(
                    Arg::new("package")
                        .help("Packages to remove")
                        .value_name("PACKAGE")
                        .required(true)
                        .num_args(1..),
                )
                .arg(
                    Arg::new("script")
                        .help("Remove the packages from the inline metadata of this R script, instead of rproj.toml")
                        .long("script")
                        .value_name("SCRIPT")
                        .num_args(1)
                        .required(false),
                )
                .arg(
                    Arg::new("no-lock")
                        .help("Only update rproj.toml, do not update rproj.lock")
                        .long("no-lock")
                        .num_args(0)
                        .required(false),
                )
                .arg(
                    Arg::new("no-sync")
                        .help("Do not re-sync the project library")
                        .long("no-sync")
                        .num_args(0)
                        .required(false)
                        .conflicts_with("no-lock"),
                ),
        )
        .subcommand(
            Command::new("deps")
                .about(ABOUT_PROJ_DEPS)
                .long_about(HELP_PROJ_DEPS)
                .display_order(0)
                .arg(
                    Arg::new("recursive")
                        .help("Show recursive (transitive) dependencies")
                        .long("recursive")
                        .short('r')
                        .num_args(0)
                        .required(false),
                )
                .arg(
                    Arg::new("json")
                        .help("JSON output")
                        .long("json")
                        .num_args(0)
                        .required(false),
                )
                .arg(
                    Arg::new("dev")
                        .help("Include dev (development) dependencies")
                        .long("dev")
                        .num_args(0)
                        .required(false),
                )
                .args(proj_repos_args()),
        )
        .subcommand(
            Command::new("scan")
                .about(ABOUT_PROJ_SCAN)
                .long_about(HELP_PROJ_SCAN)
                .display_order(0)
                .arg(
                    Arg::new("path")
                        .help("Project directory to scan (default: the current project)")
                        .value_name("PATH")
                        .num_args(1)
                        .required(false),
                )
                .arg(
                    Arg::new("files")
                        .help("Show every use of every package, with file and line")
                        .long("files")
                        .num_args(0)
                        .required(false),
                )
                .arg(
                    Arg::new("json")
                        .help("JSON output")
                        .long("json")
                        .num_args(0)
                        .required(false),
                )
                .arg(
                    Arg::new("check")
                        .help("Compare the used packages with the dependencies in rproj.toml,\nexit with status 1 if a used package is not declared")
                        .long("check")
                        .num_args(0)
                        .required(false)
                        .conflicts_with("fix"),
                )
                .arg(
                    Arg::new("strict")
                        .help("With --check, also fail if a dependency is not used")
                        .long("strict")
                        .num_args(0)
                        .required(false)
                        .requires("check"),
                )
                .arg(
                    Arg::new("fix")
                        .help("Add the used packages that are not declared to rproj.toml")
                        .long("fix")
                        .num_args(0)
                        .required(false),
                )
                .arg(
                    Arg::new("prune")
                        .help("With --fix, also remove the dependencies that are not used")
                        .long("prune")
                        .num_args(0)
                        .required(false)
                        .requires("fix"),
                )
                .arg(
                    Arg::new("dry-run")
                        .help("With --fix, only show what would change")
                        .long("dry-run")
                        .num_args(0)
                        .required(false)
                        .requires("fix"),
                )
                .arg(
                    Arg::new("no-lock")
                        .help("With --fix, only update rproj.toml, do not update rproj.lock")
                        .long("no-lock")
                        .num_args(0)
                        .required(false)
                        .requires("fix"),
                )
                .arg(
                    Arg::new("no-sync")
                        .help("With --fix, do not install the added packages")
                        .long("no-sync")
                        .num_args(0)
                        .required(false)
                        .requires("fix")
                        .conflicts_with("no-lock"),
                ),
        )
        .subcommand(
            Command::new("tree")
                .about(ABOUT_PROJ_TREE)
                .long_about(HELP_PROJ_TREE)
                .display_order(0)
                .arg(
                    Arg::new("dev")
                        .help("Include dev (development) dependencies")
                        .long("dev")
                        .num_args(0)
                        .required(false),
                )
                .arg(
                    Arg::new("no-base")
                        .help("Leave out R and the base packages")
                        .long("no-base")
                        .num_args(0)
                        .required(false),
                )
                .arg(
                    Arg::new("why")
                        .help("Invert the tree: show what pulls this package in")
                        .long("why")
                        .visible_alias("explain")
                        .value_name("PACKAGE")
                        .num_args(1)
                        .required(false),
                )
                .arg(
                    Arg::new("json")
                        .help("JSON output")
                        .long("json")
                        .num_args(0)
                        .required(false),
                )
                .args(proj_repos_args()),
        )
        .subcommand(
            Command::new("lock")
                .about(ABOUT_PROJ_LOCK)
                .long_about(HELP_PROJ_LOCK)
                .display_order(0)
                .arg(
                    Arg::new("json")
                        .help("JSON output")
                        .long("json")
                        .num_args(0)
                        .required(false),
                )
                .arg(
                    Arg::new("r-version")
                        .help(
                            "R version(s) to solve dependencies for, comma-separated to\n\
                            solve for several (e.g. --r-version 4.5,4.6). Combined with\n\
                            --platform as a cross product, one target per combination.\n\
                            Default: r-versions in [tool.rig] of rproj.toml, or one R\n\
                            version, see --help.",
                        )
                        .long("r-version")
                        .short('r')
                        .num_args(1)
                        .value_delimiter(',')
                        .required(false),
                )
                .arg(
                    Arg::new("platform")
                        .help(
                            "Platform(s) to solve binary packages for, e.g. macos, windows,\n\
                            ubuntu-24.04, or a full platform string like\n\
                            aarch64-unknown-linux-gnu-ubuntu-24.04. Comma-separated to\n\
                            solve for several (e.g. --platform macos,windows). Combined\n\
                            with --r-version as a cross product, one target per\n\
                            combination. Use --platform source to solve for source\n\
                            packages only.\n\
                            Default: platforms in [tool.rig] of rproj.toml, or this\n\
                            machine, x86_64-w64-mingw32, x86_64-unknown-linux-gnu,\n\
                            aarch64-apple-darwin and source.",
                        )
                        .long("platform")
                        .num_args(1)
                        .value_delimiter(',')
                        .required(false),
                )
                .arg(
                    Arg::new("add-platform")
                        .help(
                            "Add platform(s) to the set rig would otherwise solve for\n\
                            (rproj.toml's platforms or the default set), instead of\n\
                            replacing it. Comma-separated, and can be repeated.",
                        )
                        .long("add-platform")
                        .num_args(1)
                        .value_delimiter(',')
                        .action(clap::ArgAction::Append)
                        .required(false),
                )
                .arg(
                    Arg::new("script")
                        .help(
                            "Lock the inline metadata of this R script into <SCRIPT>.lock,\n\
                            instead of locking the project",
                        )
                        .long("script")
                        .value_name("SCRIPT")
                        .num_args(1)
                        .required(false),
                )
                .arg(
                    Arg::new("prefer-binary")
                        .help(
                            "Prefer an older version that has a binary package over a\n\
                            newer one that does not. Optionally give how many of the\n\
                            newest versions to consider, e.g. --prefer-binary=5\n\
                            (default: 3). Overrides `prefer-binary` in rproj.toml,\n\
                            --prefer-binary=0 turns it off.",
                        )
                        .long("prefer-binary")
                        .num_args(0..=1)
                        .require_equals(true)
                        .default_missing_value("3")
                        .value_parser(clap::value_parser!(usize))
                        .required(false),
                )
                .arg(exclude_newer_arg())
                .arg(
                    Arg::new("upgrade")
                        .help(
                            "Re-resolve every dependency instead of reusing an existing\n\
                            rproj.lock: re-check git/GitHub refs against their remotes,\n\
                            and re-run the solver for CRAN/PPM dependencies instead of\n\
                            keeping a pin that already satisfies rproj.toml.",
                        )
                        .long("upgrade")
                        .short('U')
                        .num_args(0)
                        .required(false),
                )
                .arg(
                    Arg::new("upgrade-package")
                        .help(
                            "Upgrade only these packages, and keep the versions\n\
                            rproj.lock pins for the rest, where they still fit.\n\
                            As <package> or <package>@<version>, e.g. cli or\n\
                            'cli@>= 3.6.4'. The version is not written to\n\
                            rproj.toml. Comma-separated, and can be repeated.",
                        )
                        .long("upgrade-package")
                        .short('P')
                        .value_name("PACKAGE")
                        .num_args(1)
                        .value_delimiter(',')
                        .action(clap::ArgAction::Append)
                        .required(false)
                        .conflicts_with("upgrade"),
                )
                .args(proj_repos_args())
                .arg(
                    Arg::new("check")
                        .help(
                            "Check that rproj.lock is up to date with rproj.toml, without\n\
                            writing it. Fails if it is missing or out of date.",
                        )
                        .long("check")
                        .num_args(0)
                        .required(false)
                        .conflicts_with_all([
                            "r-version",
                            "platform",
                            "add-platform",
                            "prefer-binary",
                            "exclude-newer",
                            "upgrade",
                            "upgrade-package",
                            "with-repos",
                            "without-repos",
                        ]),
                ),
        )
        .subcommand(
            Command::new("status")
                .about(ABOUT_PROJ_STATUS)
                .long_about(HELP_PROJ_STATUS)
                .display_order(0)
                .arg(
                    Arg::new("json")
                        .help("JSON output")
                        .long("json")
                        .num_args(0)
                        .required(false),
                ),
        )
        .subcommand(
            Command::new("sync")
                .about(ABOUT_PROJ_SYNC)
                .long_about(HELP_PROJ_SYNC)
                .display_order(0)
                .arg(
                    Arg::new("no-install-r")
                        .help(
                            "Fail if the R version the lockfile needs is not installed,\n\
                            instead of installing it",
                        )
                        .long("no-install-r")
                        .num_args(0)
                        .required(false),
                )
                .arg(
                    Arg::new("no-install-project")
                        .help(
                            "Do not install the project's own package (default:\n\
                            installed when 'type = \"package\"'). Still installed if\n\
                            another package actually depends on it.",
                        )
                        .long("no-install-project")
                        .visible_alias("no-install-self")
                        .num_args(0)
                        .required(false),
                )
                .arg(
                    Arg::new("max-concurrent")
                        .help(
                            "Maximum number of concurrent installations\n\
                            (default: number of CPU cores, see 'concurrent-installs'\n\
                            in 'rig config')",
                        )
                        .long("max-concurrent")
                        .num_args(1)
                        .value_parser(clap::value_parser!(usize))
                        .required(false),
                )
                .arg(
                    Arg::new("no-dev")
                        .help(
                            "Do not install the dev dependency group (default:\n\
                            installed alongside main). An explicit --group dev or\n\
                            --all-groups installs it anyway.",
                        )
                        .long("no-dev")
                        .num_args(0)
                        .required(false),
                )
                .arg(
                    Arg::new("group")
                        .help(
                            "Also install this dependency group, in addition to the\n\
                            default set (main, plus dev unless --no-dev). Repeat or\n\
                            comma-separate for several.",
                        )
                        .long("group")
                        .value_name("NAME")
                        .num_args(1)
                        .value_delimiter(',')
                        .action(clap::ArgAction::Append)
                        .required(false),
                )
                .arg(
                    Arg::new("all-groups")
                        .help("Install every dependency group.")
                        .long("all-groups")
                        .num_args(0)
                        .required(false),
                )
                .arg(
                    Arg::new("extra")
                        .help(
                            "Install this optional-dependency extra. Not installed by\n\
                            default. Repeat or comma-separate for several.",
                        )
                        .long("extra")
                        .value_name("NAME")
                        .num_args(1)
                        .value_delimiter(',')
                        .action(clap::ArgAction::Append)
                        .required(false),
                )
                .arg(
                    Arg::new("all-extras")
                        .help("Install every optional-dependency extra.")
                        .long("all-extras")
                        .num_args(0)
                        .required(false),
                )
                .arg(
                    Arg::new("r-version")
                        .help(
                            "Which of rproj.lock's targets to sync, when more than one\n\
                            matches this machine (default: the highest R version).\n\
                            Selects among the targets already in rproj.lock, does not\n\
                            trigger a new solve.",
                        )
                        .long("r-version")
                        .short('r')
                        .num_args(1)
                        .required(false),
                )
                .arg(
                    Arg::new("platform")
                        .help(
                            "Which of rproj.lock's targets to sync, when more than one\n\
                            matches this machine. Selects among the targets already in\n\
                            rproj.lock, does not trigger a new solve. Any spelling of the\n\
                            platform works, e.g. macos for aarch64-apple-darwin.",
                        )
                        .long("platform")
                        .num_args(1)
                        .required(false),
                )
                .arg(
                    Arg::new("inexact")
                        .help(
                            "Do not remove packages from the library that are not in\n\
                            rproj.lock (default: remove them)",
                        )
                        .long("inexact")
                        .num_args(0)
                        .required(false),
                )
                .arg(
                    Arg::new("frozen")
                        .help(
                            "Install only from rproj.lock, without touching rproj.toml.\n\
                            Fails if rproj.lock does not exist, instead of creating it.",
                        )
                        .long("frozen")
                        .num_args(0)
                        .required(false),
                )
                .arg(
                    Arg::new("locked")
                        .help(
                            "Fail if rproj.lock is missing or out of date with\n\
                            rproj.toml, instead of installing from it.",
                        )
                        .long("locked")
                        .num_args(0)
                        .required(false)
                        .conflicts_with("frozen"),
                )
                .arg(exclude_newer_arg().conflicts_with_all(["frozen", "locked"]))
                .args(proj_repos_args().map(|a| {
                    // With `--frozen`, `--with-repos <name>=<URL>` only
                    // changes where packages are downloaded from.
                    if a.get_id() == "with-repos" {
                        a.conflicts_with("locked")
                    } else {
                        a.conflicts_with_all(["frozen", "locked"])
                    }
                }))
                .arg(
                    Arg::new("dry-run")
                        .help(
                            "Show what sync would do, without installing, removing or\n\
                            writing anything",
                        )
                        .long("dry-run")
                        .num_args(0)
                        .required(false),
                )
                .arg(
                    Arg::new("check")
                        .help(
                            "Check that the project environment is in sync with\n\
                            rproj.lock, without changing anything. Fails if sync\n\
                            would install, remove or update anything.",
                        )
                        .long("check")
                        .num_args(0)
                        .required(false)
                        .conflicts_with_all(["exclude-newer", "with-repos", "without-repos"]),
                )
                .args(sysreqs_args()),
        );
    let cmd_renv = Command::new("renv")
        .about(ABOUT_PROJ_RENV)
        .display_order(0)
        .long_about(HELP_PROJ_RENV)
        .arg_required_else_help(true)
        .subcommand(
            Command::new("export")
                .about(ABOUT_PROJ_RENV_EXPORT)
                .long_about(HELP_PROJ_RENV_EXPORT)
                .display_order(0)
                .arg(
                    Arg::new("r-version")
                        .help(
                            "R version to solve dependencies for \
                             (default: same logic as `rig proj lock`)",
                        )
                        .long("r-version")
                        .short('r')
                        .num_args(1)
                        .required(false),
                )
                .arg(
                    Arg::new("platform")
                        .help(
                            "Platform to solve binary packages for, e.g. macos, windows,\n\
                            ubuntu-24.04 (default: this machine). Use --platform source\n\
                            to solve for source packages only.",
                        )
                        .long("platform")
                        .num_args(1)
                        .required(false),
                ),
        )
        .subcommand(
            Command::new("import")
                .about(ABOUT_PROJ_RENV_IMPORT)
                .long_about(HELP_PROJ_RENV_IMPORT)
                .display_order(0)
                .arg(
                    Arg::new("input")
                        .help("renv.lock file to import (e.g. renv.lock)")
                        .long("input")
                        .short('i')
                        .num_args(1)
                        .required(false),
                )
                .arg(
                    Arg::new("dependencies")
                        .help("Only merge dependencies, not metadata")
                        .long("dependencies")
                        .action(clap::ArgAction::SetTrue),
                )
                .arg(
                    Arg::new("keep-ppm-snapshots")
                        .help(
                            "Keep Posit Package Manager snapshots as they are, instead\n\
                            of using the built-in CRAN and Bioconductor repositories\n\
                            for public snapshots and `latest` for private ones.",
                        )
                        .long("keep-ppm-snapshots")
                        .action(clap::ArgAction::SetTrue),
                )
                .arg(
                    Arg::new("no-lock-versions")
                        .help("Do not create rproj.lock with the package versions of renv.lock")
                        .long("no-lock-versions")
                        .action(clap::ArgAction::SetTrue),
                )
                .arg(
                    Arg::new("force")
                        .help("Overwrite existing project files")
                        .long("force")
                        .short('f')
                        .num_args(0)
                        .required(false),
                )
                .arg(
                    Arg::new("r-version")
                        .help(
                            "R version of the project (default: the version in the renv.lock file)",
                        )
                        .long("r-version")
                        .short('r')
                        .num_args(1)
                        .required(false),
                ),
        );
    let cmd_proj = cmd_proj.subcommand(cmd_renv);

    let cmd_connect = Command::new("connect")
        .about("Interoperate with Posit Connect manifests")
        .display_order(0)
        .hide(true) // Hidden for now while experimental.
        .arg_required_else_help(true)
        .subcommand(
            Command::new("import")
                .about("Create rproj.toml and rproj.lock from a Posit Connect manifest.json")
                .display_order(0)
                .arg(
                    Arg::new("input")
                        .help("Posit Connect manifest.json file to import (default: manifest.json)")
                        .long("input")
                        .short('i')
                        .num_args(1)
                        .required(false),
                )
                .arg(
                    Arg::new("dependencies")
                        .help("Only merge dependencies, not metadata")
                        .long("dependencies")
                        .action(clap::ArgAction::SetTrue),
                )
                .arg(
                    Arg::new("keep-ppm-snapshots")
                        .help(
                            "Keep Posit Package Manager snapshots as they are, instead\n\
                            of using the built-in CRAN and Bioconductor repositories\n\
                            for public snapshots and `latest` for private ones.",
                        )
                        .long("keep-ppm-snapshots")
                        .action(clap::ArgAction::SetTrue),
                )
                .arg(
                    Arg::new("no-lock-versions")
                        .help("Do not create rproj.lock with the package versions of the manifest")
                        .long("no-lock-versions")
                        .action(clap::ArgAction::SetTrue),
                )
                .arg(
                    Arg::new("force")
                        .help("Overwrite existing project files other than rproj.toml")
                        .long("force")
                        .short('f')
                        .num_args(0)
                        .required(false),
                )
                .arg(
                    Arg::new("r-version")
                        .help("R version of the project (default: the version in the manifest)")
                        .long("r-version")
                        .short('r')
                        .num_args(1)
                        .required(false),
                )
                .arg(
                    Arg::new("platform")
                        .help(
                            "Platform(s) to lock for, e.g. ubuntu-24.04, linux or source,\n\
                            written to platforms in [tool.rig] of rproj.toml.\n\
                            Comma-separated, and can be repeated. Default: the\n\
                            platforms of `rig proj lock`.",
                        )
                        .long("platform")
                        .num_args(1)
                        .value_delimiter(',')
                        .action(clap::ArgAction::Append)
                        .required(false),
                ),
        );
    rig = rig.subcommand(cmd_proj.subcommand(cmd_connect));

    let cmd_pkg = Command::new("pkg")
        .about(ABOUT_PKG)
        .long_about(HELP_PKG)
        .display_order(0)
        .arg_required_else_help(true)
        .arg(
            Arg::new("json")
                .help("JSON output")
                .long("json")
                .num_args(0)
                .required(false),
        )
        .subcommand(
            Command::new("available")
                .about(ABOUT_PKG_AVAILABLE)
                .long_about(HELP_PKG_AVAILABLE)
                .display_order(0)
                .arg(pkg_r_version_arg(true))
                .args(pkg_repos_args())
                .arg(
                    Arg::new("json")
                        .help("JSON output")
                        .long("json")
                        .num_args(0)
                        .required(false),
                )
                .arg(
                    Arg::new("include-archived")
                        .help("Also list packages CRAN has archived")
                        .long("include-archived")
                        .num_args(0)
                        .required(false),
                ),
        )
        .subcommand(
            Command::new("deps")
                .about(ABOUT_PKG_DEPS)
                .long_about(HELP_PKG_DEPS)
                .display_order(0)
                .arg(pkg_r_version_arg(false))
                .args(pkg_repos_args())
                .arg(
                    Arg::new("package")
                        .help("package to show the dependencies of")
                        .required(true),
                )
                .arg(
                    Arg::new("version")
                        .long("version")
                        .short('v')
                        .help("package version to use (default: latest)")
                        .required(false),
                )
                .arg(
                    Arg::new("recursive")
                        .help("Show recursive (transitive) dependencies")
                        .long("recursive")
                        .short('r')
                        .num_args(0)
                        .required(false),
                )
                .arg(
                    Arg::new("dev")
                        .help("Include dev (development) dependencies")
                        .long("dev")
                        .num_args(0)
                        .required(false),
                )
                .arg(
                    Arg::new("json")
                        .help("JSON output")
                        .long("json")
                        .num_args(0)
                        .required(false),
                ),
        )
        .subcommand(
            Command::new("audit")
                .about(ABOUT_PKG_AUDIT)
                .long_about(HELP_PKG_AUDIT)
                .display_order(0)
                .args(audit_args(
                    "Library name or path to check, instead of the default library",
                    "R version whose library to check, instead of the default",
                )),
        )
        .subcommand(
            Command::new("doctor")
                .about(ABOUT_PKG_DOCTOR)
                .long_about(HELP_PKG_DOCTOR)
                .display_order(0)
                .arg(
                    Arg::new("package")
                        .help("packages to report on (default: all)")
                        .required(false)
                        .num_args(0..),
                )
                .arg(
                    Arg::new("library")
                        .help("Library name or path, instead of the default library")
                        .long("library")
                        .short('l')
                        .num_args(1)
                        .required(false),
                )
                .arg(
                    Arg::new("r-version")
                        .help("R version to operate on, instead of the default")
                        .long("r-version")
                        .short('r')
                        .num_args(1)
                        .required(false),
                )
                .arg(
                    Arg::new("dev")
                        .help("Also check the Suggests and Enhances dependencies")
                        .long("dev")
                        .num_args(0)
                        .required(false),
                )
                .arg(
                    Arg::new("stale")
                        .help(
                            "Warn about packages that rig did not install, if a LinkingTo\n\
                            dependency was built after them",
                        )
                        .long("stale")
                        .num_args(0)
                        .required(false),
                )
                .arg(
                    Arg::new("json")
                        .help("JSON output")
                        .long("json")
                        .num_args(0)
                        .required(false),
                ),
        )
        .subcommand(
            Command::new("info")
                .about(ABOUT_PKG_INFO)
                .long_about(HELP_PKG_INFO)
                .display_order(0)
                .arg(pkg_r_version_arg(true))
                .args(pkg_repos_args())
                .arg(Arg::new("package").help("package to show").required(true))
                .arg(
                    Arg::new("version")
                        .long("version")
                        .short('v')
                        .help("package version to show (default: latest)")
                        .required(false),
                )
                .arg(
                    Arg::new("versions")
                        .help("List all versions of the package, instead of the details of one")
                        .long("versions")
                        .num_args(0)
                        .required(false)
                        .conflicts_with("version"),
                )
                .arg(
                    Arg::new("readme")
                        .help("Show the README of the package, instead of its metadata")
                        .long("readme")
                        .num_args(0)
                        .required(false)
                        .conflicts_with("versions"),
                )
                .arg(
                    Arg::new("json")
                        .help("JSON output")
                        .long("json")
                        .num_args(0)
                        .required(false),
                ),
        )
        .subcommand(
            Command::new("install")
                .about(ABOUT_PKG_INSTALL)
                .long_about(HELP_PKG_INSTALL)
                .display_order(0)
                .arg(
                    Arg::new("package")
                        .help("packages to install")
                        .required(true)
                        .num_args(1..),
                )
                .arg(
                    Arg::new("library")
                        .help("Library name or path, instead of the default library")
                        .long("library")
                        .short('l')
                        .num_args(1)
                        .required(false),
                )
                .arg(
                    Arg::new("r-version")
                        .help("R version to operate on, instead of the default")
                        .long("r-version")
                        .short('r')
                        .num_args(1)
                        .required(false),
                )
                .arg(
                    Arg::new("reinstall")
                        .help("Install the packages even if they are already up to date")
                        .long("reinstall")
                        .num_args(0)
                        .required(false),
                )
                .arg(
                    Arg::new("dry-run")
                        .help("Show what would be installed, install nothing")
                        .long("dry-run")
                        .num_args(0)
                        .required(false),
                )
                .args(sysreqs_args())
                .arg(
                    Arg::new("dev")
                        .help("Include dev (development) dependencies")
                        .long("dev")
                        .num_args(0)
                        .required(false),
                )
                .arg(
                    Arg::new("ignore-unavailable")
                        .help(
                            "Skip dev dependencies that are not available in the\n\
                            repositories, instead of failing",
                        )
                        .long("ignore-unavailable")
                        .num_args(0)
                        .requires("dev")
                        .required(false),
                )
                .arg(
                    Arg::new("no-install-project")
                        .help(
                            "Do not install the local packages (paths) named on the command\n\
                            line, only their dependencies. A local package is still\n\
                            installed if another package that is installed depends on it.",
                        )
                        .long("no-install-self")
                        .visible_alias("no-install-project")
                        .num_args(0)
                        .required(false),
                )
                .arg(
                    Arg::new("platform")
                        .help(
                            "Platform to install binary packages for, e.g. macos, windows,\n\
                            ubuntu-24.04, or a full platform string like\n\
                            aarch64-unknown-linux-gnu-ubuntu-24.04 (default: this machine).\n\
                            Use --platform source to install source packages only.",
                        )
                        .long("platform")
                        .num_args(1)
                        .required(false),
                )
                .arg(
                    Arg::new("prefer-binary")
                        .help(
                            "Prefer an older version that has a binary package over a\n\
                            newer one that does not. Optionally give how many of the\n\
                            newest versions to consider, e.g. --prefer-binary=5\n\
                            (default: 3).",
                        )
                        .long("prefer-binary")
                        .num_args(0..=1)
                        .require_equals(true)
                        .default_missing_value("3")
                        .value_parser(clap::value_parser!(usize))
                        .required(false),
                )
                .arg(exclude_newer_arg())
                .args(pkg_repos_args())
                .arg(
                    Arg::new("json")
                        .help("JSON output")
                        .long("json")
                        .num_args(0)
                        .required(false),
                ),
        )
        .subcommand(
            Command::new("list")
                .aliases(["ls"])
                .about(ABOUT_PKG_LIST)
                .long_about(HELP_PKG_LIST)
                .display_order(0)
                .arg(
                    Arg::new("library")
                        .help("Library name or path, instead of the default library")
                        .long("library")
                        .short('l')
                        .num_args(1)
                        .required(false),
                )
                .arg(
                    Arg::new("r-version")
                        .help("R version to operate on, instead of the default")
                        .long("r-version")
                        .short('r')
                        .num_args(1)
                        .required(false),
                )
                .arg(
                    Arg::new("json")
                        .help("JSON output")
                        .long("json")
                        .num_args(0)
                        .required(false),
                ),
        )
        .subcommand(
            Command::new("remove")
                .aliases(["rm"])
                .about(ABOUT_PKG_REMOVE)
                .long_about(HELP_PKG_REMOVE)
                .display_order(0)
                .arg(
                    Arg::new("package")
                        .help("packages to remove")
                        .required(true)
                        .num_args(1..),
                )
                .arg(
                    Arg::new("library")
                        .help("Library name or path, instead of the default library")
                        .long("library")
                        .short('l')
                        .num_args(1)
                        .required(false),
                )
                .arg(
                    Arg::new("r-version")
                        .help("R version to operate on, instead of the default")
                        .long("r-version")
                        .short('r')
                        .num_args(1)
                        .required(false),
                )
                .arg(
                    Arg::new("force")
                        .help("Remove base packages as well, which R itself needs")
                        .long("force")
                        .num_args(0)
                        .required(false),
                )
                .arg(
                    Arg::new("json")
                        .help("JSON output")
                        .long("json")
                        .num_args(0)
                        .required(false),
                ),
        )
        .subcommand(
            Command::new("search")
                .about(ABOUT_PKG_SEARCH)
                .long_about(HELP_PKG_SEARCH)
                .display_order(0)
                .arg(
                    Arg::new("query")
                        .help("search terms")
                        .required(true)
                        .num_args(1..),
                )
                .arg(
                    Arg::new("short")
                        .help("Short output, one line per package")
                        .long("short")
                        .short('s')
                        .num_args(0)
                        .required(false),
                )
                .arg(
                    Arg::new("from")
                        .help("Rank of the first result to show")
                        .long("from")
                        .num_args(1)
                        .value_parser(clap::value_parser!(u32).range(1..))
                        .default_value("1")
                        .required(false),
                )
                .arg(
                    Arg::new("size")
                        .help("Number of results to show [default: 8, or 20 with --short]")
                        .long("size")
                        .short('n')
                        .num_args(1)
                        .value_parser(clap::value_parser!(u32))
                        .required(false),
                )
                .arg(
                    Arg::new("json")
                        .help("JSON output")
                        .long("json")
                        .num_args(0)
                        .required(false),
                )
                // The search does not depend on the installation mode, so
                // override the global --user/--admin flags with hidden versions
                // to keep them out of the help.
                .arg(
                    Arg::new("user")
                        .long("user")
                        .global(false)
                        .action(clap::ArgAction::SetTrue)
                        .hide(true),
                )
                .arg(
                    Arg::new("admin")
                        .long("admin")
                        .global(false)
                        .action(clap::ArgAction::SetTrue)
                        .hide(true),
                ),
        )
        .subcommand(
            Command::new("sync")
                .about(ABOUT_PKG_SYNC)
                .long_about(HELP_PKG_SYNC)
                .display_order(0)
                .arg(
                    Arg::new("lockfile")
                        .help("lock file to install from [default: rproj.lock]")
                        .value_name("LOCKFILE")
                        .required(false),
                )
                .arg(
                    Arg::new("library")
                        .help(
                            "Library name or path, instead of the default library of\n\
                            the R version the lock file names",
                        )
                        .long("library")
                        .short('l')
                        .num_args(1)
                        .required(false),
                )
                .arg(
                    Arg::new("r-version")
                        .help(
                            "R version to install with, an installed R version or one of\n\
                            the lock file's R versions (default: the default R version,\n\
                            if the lock file has a target for it, else the highest)",
                        )
                        .long("r-version")
                        .short('r')
                        .num_args(1)
                        .required(false),
                )
                .arg(
                    Arg::new("platform")
                        .help(
                            "Which of the lock file's targets to install, when more\n\
                            than one matches this machine. Any spelling of the\n\
                            platform works, e.g. macos for aarch64-apple-darwin.",
                        )
                        .long("platform")
                        .num_args(1)
                        .required(false),
                )
                .arg(
                    Arg::new("no-install-r")
                        .help(
                            "Fail if the R version the lock file needs is not installed,\n\
                            instead of installing it",
                        )
                        .long("no-install-r")
                        .num_args(0)
                        .required(false),
                )
                .arg(
                    Arg::new("no-install-project")
                        .help(
                            "Do not install the project's own package, if the lock file\n\
                            has one. Still installed if another package actually\n\
                            depends on it.",
                        )
                        .long("no-install-project")
                        .visible_alias("no-install-self")
                        .num_args(0)
                        .required(false),
                )
                .arg(
                    Arg::new("no-dev")
                        .help(
                            "Do not install the dev dependency group (default:\n\
                            installed alongside main). An explicit --group dev or\n\
                            --all-groups installs it anyway.",
                        )
                        .long("no-dev")
                        .num_args(0)
                        .required(false),
                )
                .arg(
                    Arg::new("group")
                        .help(
                            "Also install this dependency group, in addition to the\n\
                            default set (main, plus dev unless --no-dev). Repeat or\n\
                            comma-separate for several.",
                        )
                        .long("group")
                        .value_name("NAME")
                        .num_args(1)
                        .value_delimiter(',')
                        .action(clap::ArgAction::Append)
                        .required(false),
                )
                .arg(
                    Arg::new("all-groups")
                        .help("Install every dependency group.")
                        .long("all-groups")
                        .num_args(0)
                        .required(false),
                )
                .arg(
                    Arg::new("extra")
                        .help(
                            "Install this optional-dependency extra. Not installed by\n\
                            default. Repeat or comma-separate for several.",
                        )
                        .long("extra")
                        .value_name("NAME")
                        .num_args(1)
                        .value_delimiter(',')
                        .action(clap::ArgAction::Append)
                        .required(false),
                )
                .arg(
                    Arg::new("all-extras")
                        .help("Install every optional-dependency extra.")
                        .long("all-extras")
                        .num_args(0)
                        .required(false),
                )
                .arg(
                    Arg::new("max-concurrent")
                        .help(
                            "Maximum number of concurrent installations\n\
                            (default: number of CPU cores, see 'concurrent-installs'\n\
                            in 'rig config')",
                        )
                        .long("max-concurrent")
                        .num_args(1)
                        .value_parser(clap::value_parser!(usize))
                        .required(false),
                )
                .arg(
                    Arg::new("with-repos")
                        .help(
                            "Download the packages of a repository of the lock file\n\
                            from another server, given as name=URL, e.g.\n\
                            cran=https://ppm.example.com/cran/latest. A\n\
                            comma-separated list. Can be repeated.",
                        )
                        .long("with-repos")
                        .visible_alias("index")
                        .value_name("NAME=URL")
                        .num_args(1)
                        .action(clap::ArgAction::Append)
                        .required(false),
                )
                .arg(
                    Arg::new("dry-run")
                        .help("Show what would be installed, install nothing")
                        .long("dry-run")
                        .num_args(0)
                        .required(false),
                )
                .args(sysreqs_args()),
        )
        .subcommand(
            Command::new("tree")
                .about(ABOUT_PKG_TREE)
                .long_about(HELP_PKG_TREE)
                .display_order(0)
                .arg(pkg_r_version_arg(true))
                .args(pkg_repos_args())
                .arg(
                    Arg::new("package")
                        .help("package to show the dependency tree of")
                        .required(true),
                )
                .arg(
                    Arg::new("version")
                        .long("version")
                        .short('v')
                        .help("package version to use (default: latest)")
                        .required(false),
                )
                .arg(
                    Arg::new("dev")
                        .help("Include dev (development) dependencies")
                        .long("dev")
                        .num_args(0)
                        .required(false),
                )
                .arg(
                    Arg::new("no-base")
                        .help("Leave out R and the base packages")
                        .long("no-base")
                        .num_args(0)
                        .required(false),
                )
                .arg(
                    Arg::new("why")
                        .help("Invert the tree: show what pulls this package in")
                        .long("why")
                        .visible_alias("explain")
                        .value_name("PACKAGE")
                        .num_args(1)
                        .required(false),
                )
                .arg(
                    Arg::new("json")
                        .help("JSON output")
                        .long("json")
                        .num_args(0)
                        .required(false),
                ),
        );

    rig = rig.subcommand(cmd_pkg);

    let cmd_ppm = Command::new("ppm")
        .about(ABOUT_PPM)
        .long_about(HELP_PPM)
        .display_order(0)
        .arg_required_else_help(true)
        .arg(
            Arg::new("json")
                .help("JSON output")
                .long("json")
                .num_args(0)
                .required(false),
        )
        .subcommand(
            Command::new("pkg")
                .about(ABOUT_PPM_PKG)
                .long_about(HELP_PPM_PKG)
                .display_order(0)
                .arg_required_else_help(true)
                .subcommand(
                    Command::new("list")
                        .about(ABOUT_PPM_PKG_LIST)
                        .long_about(HELP_PPM_PKG_LIST)
                        .display_order(0)
                        .arg(
                            Arg::new("repo")
                                .help("repository name or id (default: all R and Bioconductor repositories)")
                                .long("repo")
                                .num_args(1)
                                .required(false),
                        )
                        .arg(
                            Arg::new("source")
                                .help("list the packages of this source (name or id) instead of a repository; needs a token for a name")
                                .long("source")
                                .num_args(1)
                                .conflicts_with("repo")
                                .required(false),
                        )
                        .arg(
                            Arg::new("search")
                                .help("only packages whose name contains this")
                                .long("search")
                                .short('s')
                                .num_args(1)
                                .required(false),
                        )
                        .arg(
                            Arg::new("fields")
                                .help("fields to show, comma separated (default: name,version,title)")
                                .long("fields")
                                .short('f')
                                .num_args(1)
                                .action(clap::ArgAction::Append)
                                .required(false),
                        )
                        .arg(
                            Arg::new("limit")
                                .help("maximum number of rows (default: 100)")
                                .long("limit")
                                .short('n')
                                .num_args(1)
                                .value_parser(clap::value_parser!(usize))
                                .required(false),
                        )
                        .arg(
                            Arg::new("bioc-version")
                                .help("Bioconductor version, for Bioconductor repositories (default: the newest)")
                                .long("bioc-version")
                                .num_args(1)
                                .required(false),
                        )
                        .arg(ppm_json()),
                )
                .subcommand(
                    Command::new("info")
                        .about(ABOUT_PPM_PKG_INFO)
                        .long_about(HELP_PPM_PKG_INFO)
                        .display_order(0)
                        .arg(
                            Arg::new("package")
                                .help("package to show")
                                .required(true),
                        )
                        .arg(
                            Arg::new("repo")
                                .help("repository name or id (default: the first one that has the package)")
                                .long("repo")
                                .num_args(1)
                                .required(false),
                        )
                        .arg(
                            Arg::new("bioc-version")
                                .help("Bioconductor version, for Bioconductor repositories (default: the newest)")
                                .long("bioc-version")
                                .num_args(1)
                                .required(false),
                        )
                        .arg(ppm_json()),
                )
                .subcommand(
                    Command::new("history")
                        .about(ABOUT_PPM_PKG_HISTORY)
                        .long_about(HELP_PPM_PKG_HISTORY)
                        .display_order(0)
                        .arg(
                            Arg::new("package")
                                .help("package to show the history of")
                                .required(true),
                        )
                        .arg(
                            Arg::new("repo")
                                .help("repository name or id (default: the first one that has the package)")
                                .long("repo")
                                .num_args(1)
                                .required(false),
                        )
                        .arg(
                            Arg::new("limit")
                                .help("maximum number of rows (default: 100)")
                                .long("limit")
                                .short('n')
                                .num_args(1)
                                .value_parser(clap::value_parser!(usize))
                                .required(false),
                        )
                        .arg(
                            Arg::new("bioc-version")
                                .help("Bioconductor version, for Bioconductor repositories (default: the newest)")
                                .long("bioc-version")
                                .num_args(1)
                                .required(false),
                        )
                        .arg(ppm_json()),
                )
                .subcommand(
                    Command::new("builds")
                        .about(ABOUT_PPM_PKG_BUILDS)
                        .long_about(HELP_PPM_PKG_BUILDS)
                        .display_order(0)
                        .arg(
                            Arg::new("package")
                                .help("package to list the builds of")
                                .required(true),
                        )
                        .arg(
                            Arg::new("version")
                                .help("package version to list (default: all)")
                                .long("version")
                                .short('v')
                                .num_args(1)
                                .required(false),
                        )
                        .arg(
                            Arg::new("json")
                                .help("JSON output")
                                .long("json")
                                .num_args(0)
                                .required(false),
                        ),
                )
                .subcommand(
                    Command::new("build-log")
                        .about(ABOUT_PPM_PKG_BUILD_LOG)
                        .long_about(HELP_PPM_PKG_BUILD_LOG)
                        .display_order(0)
                        .arg(
                            Arg::new("package")
                                .help("package whose build log to show")
                                .required(true),
                        )
                        .arg(
                            Arg::new("platform")
                                .help("P3M build target, e.g. macos, windows, jammy (see `rig ppm pkg builds`); default: the current platform")
                                .long("platform")
                                .short('p')
                                .num_args(1)
                                .required(false),
                        )
                        .arg(
                            Arg::new("r-version")
                                .help("R version the build is for (default: the default R version)")
                                .long("r-version")
                                .short('r')
                                .num_args(1)
                                .required(false),
                        )
                        .arg(
                            Arg::new("arch")
                                .help("CPU architecture (default: the current architecture)")
                                .long("arch")
                                .short('a')
                                .num_args(1)
                                .required(false),
                        )
                        .arg(
                            Arg::new("version")
                                .help("package version (default: latest)")
                                .long("version")
                                .short('v')
                                .num_args(1)
                                .required(false),
                        )
                        .arg(
                            Arg::new("json")
                                .help("JSON output")
                                .long("json")
                                .num_args(0)
                                .required(false),
                        ),
                )
                .subcommand(
                    Command::new("downloads")
                        .about(ABOUT_PPM_PKG_DOWNLOADS)
                        .long_about(HELP_PPM_PKG_DOWNLOADS)
                        .display_order(0)
                        .arg(
                            Arg::new("package")
                                .help("packages to count the downloads of")
                                .required(true)
                                .num_args(1..),
                        )
                        .arg(
                            Arg::new("days")
                                .help("number of days to count (default: 30)")
                                .long("days")
                                .num_args(1)
                                .value_parser(clap::value_parser!(u32).range(1..))
                                .required(false),
                        )
                        .arg(
                            Arg::new("daily")
                                .help("downloads per day, one request per day and package")
                                .long("daily")
                                .num_args(0)
                                .required(false),
                        )
                        .arg(ppm_json()),
                )
                .subcommand(
                    Command::new("vulns")
                        .about(ABOUT_PPM_PKG_VULNS)
                        .long_about(HELP_PPM_PKG_VULNS)
                        .display_order(0)
                        .arg(
                            Arg::new("package")
                                .help("packages to show (default: all)")
                                .required(false)
                                .num_args(1..),
                        )
                        .arg(
                            Arg::new("repo")
                                .help("repository name or id (default: all R and Bioconductor repositories)")
                                .long("repo")
                                .num_args(1)
                                .required(false),
                        )
                        .arg(ppm_json()),
                )
                .subcommand(
                    Command::new("publish")
                        .about(ABOUT_PPM_PKG_PUBLISH)
                        .long_about(HELP_PPM_PKG_PUBLISH)
                        .display_order(0)
                        .arg(
                            Arg::new("path")
                                .help("package file, or package directory to build (default: current directory)")
                                .required(false),
                        )
                        .arg(
                            Arg::new("source")
                                .help("local source to publish to, name or id")
                                .long("source")
                                .num_args(1)
                                .required(true),
                        )
                        .arg(
                            Arg::new("binary")
                                .help("the file is a binary package, needs --distro")
                                .long("binary")
                                .num_args(0)
                                .required(false),
                        )
                        .arg(
                            Arg::new("distro")
                                .help("platform of a binary package, e.g. jammy")
                                .long("distro")
                                .num_args(1)
                                .required(false),
                        )
                        .arg(
                            Arg::new("overwrite")
                                .help("replace the same version if it is already there")
                                .long("overwrite")
                                .num_args(0)
                                .required(false),
                        )
                        .arg(ppm_json()),
                ),
        )
        .subcommand(
            Command::new("platforms")
                .about(ABOUT_PPM_PLATFORMS)
                .long_about(HELP_PPM_PLATFORMS)
                .display_order(0)
                .arg(
                    Arg::new("all")
                        .help("Also list the platforms P3M has retired")
                        .long("all")
                        .num_args(0)
                        .required(false),
                )
                .arg(
                    Arg::new("json")
                        .help("JSON output")
                        .long("json")
                        .num_args(0)
                        .required(false),
                ),
        )
        .subcommand(
            Command::new("r-versions")
                .about(ABOUT_PPM_R_VERSIONS)
                .long_about(HELP_PPM_R_VERSIONS)
                .display_order(0)
                .arg(
                    Arg::new("json")
                        .help("JSON output")
                        .long("json")
                        .num_args(0)
                        .required(false),
                ),
        )
        .subcommand(
            Command::new("status")
                .about(ABOUT_PPM_STATUS)
                .long_about(HELP_PPM_STATUS)
                .display_order(0)
                .arg(
                    Arg::new("json")
                        .help("JSON output")
                        .long("json")
                        .num_args(0)
                        .required(false),
                ),
        )
        .subcommand(
            Command::new("repos")
                .about(ABOUT_PPM_REPOS)
                .long_about(HELP_PPM_REPOS)
                .display_order(0)
                .arg(
                    Arg::new("all")
                        .help("also list hidden repositories")
                        .long("all")
                        .num_args(0)
                        .required(false),
                )
                .arg(
                    Arg::new("type")
                        .help("only repositories of this type, e.g. R, Bioconductor, Python")
                        .long("type")
                        .num_args(1)
                        .required(false),
                )
                .arg(ppm_json()),
        )
        .subcommand(
            Command::new("snapshots")
                .about(ABOUT_PPM_SNAPSHOTS)
                .long_about(HELP_PPM_SNAPSHOTS)
                .display_order(0)
                .arg(
                    Arg::new("repo")
                        .help("repository name or id (default: all R and Bioconductor repositories)")
                        .required(false),
                )
                .arg(
                    Arg::new("limit")
                        .help("maximum number of rows (default: 20)")
                        .long("limit")
                        .short('n')
                        .num_args(1)
                        .value_parser(clap::value_parser!(usize))
                        .required(false),
                )
                .arg(
                    Arg::new("all")
                        .help("list all snapshots")
                        .long("all")
                        .num_args(0)
                        .conflicts_with("limit")
                        .required(false),
                )
                .arg(
                    Arg::new("bioc-version")
                        .help("Bioconductor version, for Bioconductor repositories (default: the newest)")
                        .long("bioc-version")
                        .num_args(1)
                        .required(false),
                )
                .arg(
                    Arg::new("since")
                        .help("only snapshots on or after this date, YYYY-MM-DD")
                        .long("since")
                        .num_args(1)
                        .required(false),
                )
                .arg(ppm_json()),
        )
        .subcommand(
            Command::new("sources")
                .about(ABOUT_PPM_SOURCES)
                .long_about(HELP_PPM_SOURCES)
                .display_order(0)
                .arg(
                    Arg::new("repo")
                        .help("repository name or id (default: all sources, needs a token)")
                        .required(false),
                )
                .arg(ppm_json()),
        )
        .subcommand(
            Command::new("transactions")
                .about(ABOUT_PPM_TRANSACTIONS)
                .long_about(HELP_PPM_TRANSACTIONS)
                .display_order(0)
                .arg(
                    Arg::new("repo")
                        .help("repository name or id (default: all R and Bioconductor repositories)")
                        .required(false),
                )
                .arg(
                    Arg::new("source")
                        .help("source name or id (default: all sources of the repository)")
                        .long("source")
                        .num_args(1)
                        .required(false),
                )
                .arg(
                    Arg::new("bioc-version")
                        .help("Bioconductor version, for Bioconductor repositories (default: the newest)")
                        .long("bioc-version")
                        .num_args(1)
                        .required(false),
                )
                .arg(
                    Arg::new("limit")
                        .help("maximum number of rows (default: 20)")
                        .long("limit")
                        .short('n')
                        .num_args(1)
                        .value_parser(clap::value_parser!(usize))
                        .required(false),
                )
                .arg(ppm_json()),
        )
        .subcommand(
            Command::new("url")
                .about(ABOUT_PPM_URL)
                .long_about(HELP_PPM_URL)
                .display_order(0)
                .arg(
                    Arg::new("repo")
                        .help("print the URL of this repository (default: the first R repository)")
                        .long("repo")
                        .num_args(1)
                        .required(false),
                )
                .arg(
                    Arg::new("snapshot")
                        .help("snapshot, a date (YYYY-MM-DD) or `latest` (default: latest)")
                        .long("snapshot")
                        .num_args(1)
                        .required(false),
                )
                .arg(
                    Arg::new("platform")
                        .help("Linux binaries for this platform: a P3M build target, e.g. noble, a rig platform string, or `current`")
                        .long("platform")
                        .short('p')
                        .num_args(1)
                        .required(false),
                )
                .arg(ppm_json()),
        )
        .subcommand(
            Command::new("whoami")
                .about(ABOUT_PPM_WHOAMI)
                .long_about(HELP_PPM_WHOAMI)
                .display_order(0)
                .arg(ppm_json()),
        )
        .subcommand(
            Command::new("builds")
                .about(ABOUT_PPM_PKG_BUILDS)
                .long_about(HELP_PPM_PKG_BUILDS)
                .display_order(0)
                .hide(true)
                .arg(
                    Arg::new("package")
                        .help("package to list the builds of")
                        .required(true),
                )
                .arg(
                    Arg::new("version")
                        .help("package version to list (default: all)")
                        .long("version")
                        .short('v')
                        .num_args(1)
                        .required(false),
                )
                .arg(
                    Arg::new("json")
                        .help("JSON output")
                        .long("json")
                        .num_args(0)
                        .required(false),
                ),
        )
        .subcommand(
            Command::new("build-log")
                .about(ABOUT_PPM_PKG_BUILD_LOG)
                .long_about(HELP_PPM_PKG_BUILD_LOG)
                .display_order(0)
                .hide(true)
                .arg(
                    Arg::new("package")
                        .help("package whose build log to show")
                        .required(true),
                )
                .arg(
                    Arg::new("platform")
                        .help("P3M build target, e.g. macos, windows, jammy (see `rig ppm pkg builds`); default: the current platform")
                        .long("platform")
                        .short('p')
                        .num_args(1)
                        .required(false),
                )
                .arg(
                    Arg::new("r-version")
                        .help("R version the build is for (default: the default R version)")
                        .long("r-version")
                        .short('r')
                        .num_args(1)
                        .required(false),
                )
                .arg(
                    Arg::new("arch")
                        .help("CPU architecture (default: the current architecture)")
                        .long("arch")
                        .short('a')
                        .num_args(1)
                        .required(false),
                )
                .arg(
                    Arg::new("version")
                        .help("package version (default: latest)")
                        .long("version")
                        .short('v')
                        .num_args(1)
                        .required(false),
                )
                .arg(
                    Arg::new("json")
                        .help("JSON output")
                        .long("json")
                        .num_args(0)
                        .required(false),
                ),
        );

    rig = rig.subcommand(cmd_ppm);

    let auth_url = || {
        Arg::new("url")
            .help("URL or name of a repository, or URL of a Package Manager instance (default: PACKAGEMANAGER_ADDRESS)")
            .required(false)
    };
    let auth_username = || {
        Arg::new("username")
            .help("username, for the system credential store")
            .long("username")
            .short('u')
            .num_args(1)
            .required(false)
    };
    let cmd_auth = Command::new("auth")
        .about(ABOUT_AUTH)
        .long_about(HELP_AUTH)
        .display_order(0)
        .arg_required_else_help(true)
        .arg(
            Arg::new("json")
                .help("JSON output")
                .long("json")
                .num_args(0)
                .required(false),
        )
        .subcommand(
            Command::new("login")
                .about(ABOUT_AUTH_LOGIN)
                .long_about(HELP_AUTH_LOGIN)
                .display_order(0)
                .arg(auth_url())
                .arg(auth_username())
                .arg(
                    Arg::new("password")
                        .help("password, `-` reads it from the standard input (default: ask)")
                        .long("password")
                        .num_args(1)
                        .required(false),
                )
                .arg(
                    Arg::new("no-browser")
                        .help("do not open the browser for SSO, only print the URL")
                        .long("no-browser")
                        .num_args(0)
                        .required(false),
                ),
        )
        .subcommand(
            Command::new("logout")
                .about(ABOUT_AUTH_LOGOUT)
                .long_about(HELP_AUTH_LOGOUT)
                .display_order(0)
                .arg(auth_url())
                .arg(auth_username()),
        )
        .subcommand(
            Command::new("status")
                .about(ABOUT_AUTH_STATUS)
                .long_about(HELP_AUTH_STATUS)
                .display_order(0)
                .arg(Arg::new("url").help("only show this URL").required(false))
                .arg(
                    Arg::new("connect")
                        .help("check PPM SSO tokens with the server")
                        .long("connect")
                        .num_args(0)
                        .required(false),
                )
                .arg(
                    Arg::new("json")
                        .help("JSON output")
                        .long("json")
                        .num_args(0)
                        .required(false),
                ),
        )
        .subcommand(
            Command::new("token")
                .about(ABOUT_AUTH_TOKEN)
                .long_about(HELP_AUTH_TOKEN)
                .display_order(0)
                .arg(auth_url())
                .arg(auth_username()),
        );

    rig = rig.subcommand(cmd_auth);

    let cmd_repos_setup = Command::new("setup")
        .about(ABOUT_REPOS_SETUP)
        .long_about(HELP_REPOS_SETUP)
        .display_order(0)
        .arg(
            Arg::new("r-version")
                .help("R version to set up repositories for (default: all)")
                .long("r-version")
                .short('r')
                .num_args(1)
                .required(false),
        )
        .arg(
            Arg::new("with-repos")
                .help(
                    "Repositories to enable, in addition to the ones enabled by default.\n\
                    If --without-repos is also specified (without a value), then only these\n\
                    repositories will be enabled.",
                )
                .long("with-repos")
                .num_args(1)
                .require_equals(true)
                .default_missing_value("DEFAULT REPOSITORIES")
                .required(false),
        )
        .arg(
            Arg::new("without-repos")
                .help(
                    "Do not set up package repositories.\n\
                    Alternatively, specify which ones to skip, a comma-separated list,\n\
                    given with '=', e.g. --without-repos=cran.\n\
                    If --with-repos is also specified, then only the repositories in that\n\
                    argument will be enabled.",
                )
                .long("without-repos")
                .num_args(0..=1)
                .require_equals(true)
                .default_missing_value("ALL REPOSITORIES")
                .required(false),
        );

    let cmd_repos = Command::new("repos")
        .about(ABOUT_REPOS)
        .display_order(0)
        .long_about(HELP_REPOS)
        .arg_required_else_help(true)
        .arg(
            Arg::new("json")
                .help("JSON output")
                .long("json")
                .num_args(0)
                .required(false),
        )
        .subcommand(
            Command::new("add")
                .about(ABOUT_REPOS_ADD)
                .long_about(HELP_REPOS_ADD)
                .display_order(0)
                .arg(
                    Arg::new("name")
                        .help("Name of the repository, e.g. 'acme'")
                        .required(true),
                )
                .arg(
                    Arg::new("url")
                        .help("URL of the repository, e.g. 'https://cran.acme.com'")
                        .required(true),
                )
                .arg(
                    Arg::new("title")
                        .help("Short title of the repository")
                        .long("title")
                        .num_args(1)
                        .required(false),
                )
                .arg(
                    Arg::new("description")
                        .help("Longer description of the repository")
                        .long("description")
                        .num_args(1)
                        .required(false),
                )
                .arg(
                    Arg::new("type")
                        .help("Type of the repository, detected if not given")
                        .long("type")
                        .num_args(1)
                        .value_parser(repo_type_values())
                        .required(false),
                )
                .arg(
                    Arg::new("no-extend")
                        .help("Do not use extended metadata for the repository")
                        .long("no-extend")
                        .num_args(0)
                        .required(false),
                )
                .arg(
                    Arg::new("force")
                        .help("Replace the repository if it already exists")
                        .long("force")
                        .num_args(0)
                        .required(false),
                )
                .arg(
                    Arg::new("enable")
                        .help("Also enable the repository, see `rig repos enable`")
                        .long("enable")
                        .num_args(0)
                        .required(false),
                )
                .arg(
                    Arg::new("r-version")
                        .help("With --enable, R version to enable the repository for (default: the default R version), can be repeated")
                        .long("r-version")
                        .short('r')
                        .num_args(1)
                        .action(clap::ArgAction::Append)
                        .requires("enable")
                        .required(false),
                )
                .arg(
                    Arg::new("all-versions")
                        .help("With --enable, enable the repository for all R versions, also the ones installed later")
                        .long("all-versions")
                        .num_args(0)
                        .conflicts_with("r-version")
                        .requires("enable")
                        .required(false),
                ),
        )
        .subcommand(
            Command::new("disable")
                .about(ABOUT_REPOS_DISABLE)
                .long_about(HELP_REPOS_DISABLE)
                .display_order(0)
                .arg(
                    Arg::new("name")
                        .help("Name(s) of the repositories, e.g. 'P3M' (case insensitive)")
                        .num_args(1..)
                        .required(true),
                )
                .arg(
                    Arg::new("r-version")
                        .help("R version to disable the repositories for (default: the default R version), can be repeated")
                        .long("r-version")
                        .short('r')
                        .num_args(1)
                        .action(clap::ArgAction::Append)
                        .required(false),
                )
                .arg(
                    Arg::new("all-versions")
                        .help("Disable the repositories for all installed R versions")
                        .long("all-versions")
                        .num_args(0)
                        .conflicts_with("r-version")
                        .required(false),
                ),
        )
        .subcommand(
            Command::new("enable")
                .about(ABOUT_REPOS_ENABLE)
                .long_about(HELP_REPOS_ENABLE)
                .display_order(0)
                .arg(
                    Arg::new("name")
                        .help("Name(s) of the repositories, e.g. 'Bioconductor' (case insensitive)")
                        .num_args(1..)
                        .required(true),
                )
                .arg(
                    Arg::new("r-version")
                        .help("R version to enable the repositories for (default: the default R version), can be repeated")
                        .long("r-version")
                        .short('r')
                        .num_args(1)
                        .action(clap::ArgAction::Append)
                        .required(false),
                )
                .arg(
                    Arg::new("all-versions")
                        .help("Enable the repositories for all installed R versions")
                        .long("all-versions")
                        .num_args(0)
                        .conflicts_with("r-version")
                        .required(false),
                ),
        )
        .subcommand(
            Command::new("list")
                .about(ABOUT_REPOS_LIST)
                .long_about(HELP_REPOS_LIST)
                .display_order(0)
                .arg(
                    Arg::new("json")
                        .help("JSON output")
                        .long("json")
                        .num_args(0)
                        .required(false),
                )
                .arg(
                    Arg::new("all")
                        .help("Show all repositories, not just the enabled ones")
                        .long("all")
                        .num_args(0)
                        .required(false),
                )
                .arg(
                    Arg::new("raw")
                        .help("Do not resolve `%` variables in repository URLs.")
                        .long("raw")
                        .num_args(0)
                        .required(false),
                )
                .arg(
                    Arg::new("r-version")
                        .help("R version to list repositories for, instead of the default")
                        .long("r-version")
                        .short('r')
                        .num_args(1)
                        .required(false),
                ),
        )
        .subcommand(
            Command::new("available")
                .about(ABOUT_REPOS_AVAILABLE)
                .long_about(HELP_REPOS_AVAILABLE)
                .display_order(0)
                .arg(
                    Arg::new("json")
                        .help("JSON output")
                        .long("json")
                        .num_args(0)
                        .required(false),
                )
                .arg(
                    Arg::new("name")
                        .help("Repository to show in detail, e.g. 'P3M' (case insensitive)")
                        .required(false),
                ),
        )
        .subcommand(
            Command::new("status")
                .about(ABOUT_REPOS_STATUS)
                .long_about(HELP_REPOS_STATUS)
                .display_order(0)
                .arg(
                    Arg::new("json")
                        .help("JSON output")
                        .long("json")
                        .num_args(0)
                        .required(false),
                )
                .arg(
                    Arg::new("all")
                        .help("Check all repositories, not just the enabled ones")
                        .long("all")
                        .num_args(0)
                        .required(false),
                )
                .arg(
                    Arg::new("raw")
                        .help("Show repository URLs without resolving `%` variables.")
                        .long("raw")
                        .num_args(0)
                        .required(false),
                )
                .arg(
                    Arg::new("r-version")
                        .help("R version to check repositories for, instead of the default")
                        .long("r-version")
                        .short('r')
                        .num_args(1)
                        .required(false),
                ),
        )
        .subcommand(
            Command::new("rm")
                .about(ABOUT_REPOS_RM)
                .long_about(HELP_REPOS_RM)
                .display_order(0)
                .arg(
                    Arg::new("name")
                        .help("Name(s) of the repositories to remove (case insensitive)")
                        .num_args(1..)
                        .required(true),
                ),
        )
        .subcommand(cmd_repos_setup);

    rig = rig.subcommand(cmd_repos);

    #[cfg(debug_assertions)]
    {
        let cmd_test = Command::new("test")
            .about("Run tests (for rig developers)")
            .display_order(0)
            // Developer-only command; it exists in debug builds only, but the
            // website's CLI reference is generated from a debug build on CI, so
            // keep it out of the reference explicitly.
            .hide(reference_mode())
            .arg_required_else_help(true)
            .subcommand(
                Command::new("read-rds")
                    .about("Test reading RDS files")
                    .display_order(0)
                    .arg(Arg::new("path").required(true)),
            )
            .subcommand(
                Command::new("read-packages-rds")
                    .about("Test reading packages from RDS files")
                    .display_order(0)
                    .arg(Arg::new("path").required(true)),
            )
            .subcommand(
                Command::new("parse-platform-string")
                    .about("Test parsing platform strings")
                    .display_order(0)
                    .arg(Arg::new("platform").required(true)),
            )
            .subcommand(
                Command::new("platform-to-pkg-type")
                    .about("Test repo directory for platform string")
                    .display_order(0)
                    .arg(Arg::new("platform").required(true))
                    .arg(Arg::new("r-version").required(true).long("r-version")),
            )
            .subcommand(
                Command::new("binary-index")
                    .about("Show a package's binary index from P3M")
                    .display_order(0)
                    .arg(Arg::new("package").required(true))
                    .arg(
                        Arg::new("version")
                            .help("package version to show, defaults to the newest")
                            .long("version"),
                    )
                    .arg(
                        Arg::new("platform")
                            .help("target platform, defaults to the current one")
                            .long("platform"),
                    )
                    .arg(
                        Arg::new("r-version")
                            .help("target R version, needed to look up binaries")
                            .long("r-version"),
                    ),
            );
        rig = rig.subcommand(cmd_test);
    }

    rig = rig
        .arg(
            Arg::new("quiet")
                .help("Show only warnings and errors (overrides `--verbose`)")
                .short('q')
                .long("quiet")
                .required(false)
                .action(clap::ArgAction::Count),
        )
        .arg(
            Arg::new("verbose")
                .help("Show debug messages, use `-vv` for even more")
                .short('v')
                .long("verbose")
                .required(false)
                .action(clap::ArgAction::Count),
        )
        .arg(
            Arg::new("json")
                .help("Output JSON")
                .long("json")
                .num_args(0)
                .required(false),
        );

    rig = rig
        .arg(
            Arg::new("user")
                .help("Run in user mode (overrides RIG_MODE and config)")
                .long("user")
                .global(true)
                .action(clap::ArgAction::SetTrue)
                .conflicts_with("admin"),
        )
        .arg(
            Arg::new("admin")
                .help("Run in admin mode (overrides RIG_MODE and config)")
                .long("admin")
                .global(true)
                .action(clap::ArgAction::SetTrue),
        )
        .arg(
            Arg::new("no-cache")
                .help("Do not read or write rig's cache (overrides RIG_NO_CACHE and config)")
                .long("no-cache")
                .global(true)
                .action(clap::ArgAction::SetTrue),
        )
        .arg(
            Arg::new("cache-dir")
                .help("Path to the cache directory (overrides RIG_CACHE_DIR and config)")
                .long("cache-dir")
                .value_name("CACHE_DIR")
                .global(true)
                .num_args(1)
                .value_parser(clap::builder::NonEmptyStringValueParser::new()),
        )
        .arg(
            Arg::new("sandbox")
                .help(
                    "Whether to sandbox package builds: auto, required or off \
                     (overrides RIG_SANDBOX and config)",
                )
                .long("sandbox")
                .value_name("MODE")
                .global(true)
                .num_args(1)
                .value_parser(["auto", "required", "off"]),
        );

    let cmd_audit = Command::new("audit")
        .about(ABOUT_AUDIT)
        .long_about(HELP_AUDIT)
        .display_order(0)
        .args(audit_args(
            "Library name or path to check, instead of the project or the default library",
            "R version whose library to check, instead of the project or the default",
        ));

    rig = rig
        .subcommand(cmd_audit)
        .subcommand(cmd_default)
        .subcommand(cmd_list)
        .subcommand(cmd_add)
        .subcommand(cmd_rm)
        .subcommand(cmd_self)
        .subcommand(cmd_system)
        .subcommand(cmd_rtools())
        .subcommand(cmd_resolve)
        .subcommand(cmd_rstudio)
        .subcommand(cmd_library)
        .subcommand(cmd_cache)
        .subcommand(cmd_available)
        .subcommand(cmd_run)
        .subcommand(cmd_tool());

    add_name_headers(&mut rig, "rig");

    if reference_mode() {
        add_alias_markers(&mut rig);
    }

    rig
}

// With `rig run --cmd <command> [args...]` everything after `--cmd` is passed
// on to `R CMD <command>`, including arguments that happen to be rig's own
// flags, e.g. `rig run --cmd check --help`. Insert the `--` separator that
// tells clap to stop parsing arguments, so users don't need to type it.
// Nothing after the first `--cmd` token is modified, and `--cmd` is not an
// argument of any other rig command.
fn rcmd_argv<I>(argv: I) -> Vec<std::ffi::OsString>
where
    I: IntoIterator<Item = std::ffi::OsString>,
{
    use std::ffi::{OsStr, OsString};
    let mut out: Vec<OsString> = Vec::new();
    let mut argv = argv.into_iter();
    while let Some(arg) = argv.next() {
        let is_cmd = arg.as_os_str() == OsStr::new("--cmd");
        out.push(arg);
        if !is_cmd {
            continue;
        }
        let rest: Vec<OsString> = argv.collect();
        if let Some(first) = rest.first() {
            if first.as_os_str() != OsStr::new("--") {
                out.push(OsString::from("--"));
            }
        }
        out.extend(rest);
        break;
    }
    out
}

/// Whether `arg` is an existing file that `rig run <arg>` runs as a script,
/// same as `rig run -f <arg>`: a `.R` file, or any file that starts with
/// `#!`, so a script with a `#!/usr/bin/env -S rig run` line can have any
/// name.
pub fn is_r_script_file(arg: &str) -> bool {
    use std::io::Read;
    let path = std::path::Path::new(arg);
    if !path.is_file() {
        return false;
    }
    if path
        .extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("r"))
    {
        return true;
    }
    let mut start = [0u8; 2];
    std::fs::File::open(path)
        .and_then(|mut f| f.read_exact(&mut start))
        .is_ok_and(|_| &start == b"#!")
}

// Global options that take a value, in a separate argument unless they are
// written as `--opt=value`.
const GLOBAL_VALUE_OPTS: [&str; 2] = ["--cache-dir", "--sandbox"];

// `rig run` options that take a value, in a separate argument unless they
// are written as `--opt=value` or `-oVALUE`.
const RUN_VALUE_OPTS: [&str; 8] = [
    "-r",
    "--r-version",
    "-t",
    "--app-type",
    "-e",
    "--eval",
    "-f",
    "--script",
];

// Splits `rig`'s raw arguments before clap sees them.
//
// `rig run --cmd <command> [args...]`: unchanged, delegates to
// `rcmd_argv()` -- a literal `--` is auto-inserted right after `--cmd` so
// clap doesn't reinterpret the R CMD command's own flags as rig's.
//
// `rig run [...] <script> [args...]` and `rig run [...] -f <script>
// [args...]`: every argument after the script goes to the script as is,
// even if it looks like a flag of rig, or it is a `--`. This is what a
// script with a `#!/usr/bin/env -S rig run` line needs. A `--` is inserted
// before these arguments, so clap puts them into `command` unchanged.
//
// `rig run [...] -- <r-args...>` (otherwise): a literal `--` separates rig's
// own arguments (an eval expression, or an app or project script name and
// its own arguments) from raw R/`Rscript` engine flags, e.g.
// `rig run -- --vanilla` or `rig run report --format pdf -- --vanilla`.
// Everything from that `--` onward is pulled out *here*, before clap ever
// sees it, so it can never collide with rig's own flags (not even the
// built-in `--help`/`--version`), and returned separately for `sc_run()` to
// forward straight to the R process. `--` is not otherwise meaningful to
// any rig command.
fn split_run_args<I>(argv: I) -> (Vec<std::ffi::OsString>, Vec<String>)
where
    I: IntoIterator<Item = std::ffi::OsString>,
{
    use std::ffi::OsStr;
    let argv: Vec<std::ffi::OsString> = argv.into_iter().collect();
    // `rig tool run` passes its arguments to the tool, clap handles them.
    if first_subcommand(&argv) == Some("tool") {
        return (argv, vec![]);
    }
    if argv.iter().any(|a| a.as_os_str() == OsStr::new("--cmd")) {
        return (rcmd_argv(argv), vec![]);
    }
    let mut out = Vec::new();
    let mut iter = argv.into_iter();
    // argv[0], then global flags up to the subcommand.
    let mut is_run = false;
    if let Some(arg0) = iter.next() {
        out.push(arg0);
    }
    while let Some(arg) = iter.next() {
        let flag = arg.to_string_lossy().starts_with('-');
        is_run = arg.as_os_str() == OsStr::new("run");
        let takes_value = GLOBAL_VALUE_OPTS.contains(&arg.to_string_lossy().as_ref());
        out.push(arg);
        if !flag {
            break;
        }
        if takes_value {
            if let Some(value) = iter.next() {
                out.push(value);
            }
        }
    }
    // Only scripts given before the first non-script positional argument
    // count, the arguments of an app or a project script are not checked.
    let mut seen_positional = false;
    while let Some(arg) = iter.next() {
        if arg.as_os_str() == OsStr::new("--") {
            return (
                out,
                iter.map(|a| a.to_string_lossy().into_owned()).collect(),
            );
        }
        let s = arg.to_string_lossy().into_owned();
        out.push(arg);
        if !is_run || seen_positional {
            continue;
        }
        let script = if s == "-f" || s == "--script" {
            match iter.next() {
                Some(file) => {
                    out.push(file);
                    true
                }
                None => false,
            }
        } else if s.starts_with("--script=") || (s.starts_with("-f") && s.len() > 2) {
            true
        } else if RUN_VALUE_OPTS.contains(&s.as_str()) || GLOBAL_VALUE_OPTS.contains(&s.as_str()) {
            if let Some(value) = iter.next() {
                out.push(value);
            }
            false
        } else if s.starts_with('-') {
            false
        } else {
            seen_positional = true;
            is_r_script_file(&s)
        };
        if script {
            out.push(std::ffi::OsString::from("--"));
            out.extend(iter);
            return (out, vec![]);
        }
    }
    (out, vec![])
}

/// The subcommand in rig's raw arguments: the first argument after the
/// global flags (and their values).
fn first_subcommand(argv: &[std::ffi::OsString]) -> Option<&str> {
    let mut iter = argv.iter().skip(1);
    while let Some(arg) = iter.next() {
        let arg = arg.to_str()?;
        if !arg.starts_with('-') {
            return Some(arg);
        }
        if GLOBAL_VALUE_OPTS.contains(&arg) {
            iter.next();
        }
    }
    None
}

static RUN_R_ARGS: std::sync::OnceLock<Vec<String>> = std::sync::OnceLock::new();

/// Raw R engine flags typed after a literal `--` in `rig run ... -- <flags>`
/// (empty unless the matched subcommand is `run` and `--cmd` was not given;
/// see `split_run_args()`).
pub fn run_r_args() -> &'static [String] {
    RUN_R_ARGS.get().map(|v| v.as_slice()).unwrap_or(&[])
}

pub fn parse_args() -> ArgMatches {
    let (argv, r_args) = split_run_args(std::env::args_os());
    let _ = RUN_R_ARGS.set(r_args);
    match rig_app().try_get_matches_from(argv) {
        Ok(matches) => matches,
        Err(e) => {
            use clap::error::ErrorKind::*;
            match e.kind() {
                // Help output: page it when interactive, then exit cleanly.
                DisplayHelp | DisplayHelpOnMissingArgumentOrSubcommand => {
                    show_help(&e);
                    std::process::exit(0);
                }
                // Version and real parse errors keep clap's default behavior
                // (version -> stdout / exit 0, errors -> stderr / exit 2).
                _ => e.exit(),
            }
        }
    }
}

// Display clap help output, paging it through `$PAGER` (defaulting to `less`)
// when stdout is a terminal, mirroring how git pages its help. When stdout is
// not a terminal, or the pager is disabled/unavailable, the help is printed
// directly (clap strips ANSI colors automatically for non-terminals).
fn show_help(err: &clap::Error) {
    use std::io::IsTerminal;

    // Non-interactive: let clap print (it auto-strips color) and return.
    if !std::io::stdout().is_terminal() {
        let _ = err.print();
        return;
    }

    // Colored help text. `.ansi()` forces clap's own styling on even though we
    // capture to a String; the ABOUT_*/HELP_* constants already carry escapes.
    crate::pager::page_text(&err.render().ansi().to_string());
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::OsString;

    fn rcmd(argv: &[&str]) -> Vec<String> {
        rcmd_argv(argv.iter().map(OsString::from))
            .iter()
            .map(|x| x.to_string_lossy().into_owned())
            .collect()
    }

    #[test]
    fn normalize_rversion_arg_handles_oldrel_and_arch_suffix() {
        for (input, expected) in [
            ("oldrel-1", "oldrel/1"),
            ("oldrel-1-x86_64", "oldrel/1-x86_64"),
            ("oldrel-12-arm64", "oldrel/12-arm64"),
            ("oldrel/1-x86_64", "oldrel/1-x86_64"),
            ("oldrel-x86_64", "oldrel-x86_64"),
            ("release-x86_64", "release-x86_64"),
            ("4.3-x86_64", "4.3-x86_64"),
        ] {
            assert_eq!(normalize_rversion_arg(input).unwrap(), expected);
        }
    }

    #[test]
    fn test_rcmd_argv_no_cmd() {
        assert_eq!(
            rcmd(&["rig", "run", "-e", "1+1"]),
            ["rig", "run", "-e", "1+1"]
        );
        assert_eq!(rcmd(&[]), Vec::<String>::new());
    }

    #[test]
    fn test_rcmd_argv_inserts_separator() {
        assert_eq!(
            rcmd(&["rig", "run", "--cmd", "check", "pkg.tar.gz"]),
            ["rig", "run", "--cmd", "--", "check", "pkg.tar.gz"]
        );
    }

    #[test]
    fn add_takes_several_versions() {
        let matches = rig_app()
            .try_get_matches_from(["rig", "add", "4.5", "release", "devel"])
            .unwrap();
        let (_name, sub) = matches.subcommand().unwrap();
        let vers: Vec<&String> = sub.get_many::<String>("str").unwrap().collect();
        assert_eq!(vers, ["4.5", "release", "devel"]);

        let matches = rig_app().try_get_matches_from(["rig", "add"]).unwrap();
        let (_name, sub) = matches.subcommand().unwrap();
        let vers: Vec<&String> = sub.get_many::<String>("str").unwrap().collect();
        assert_eq!(vers, ["release"]);
    }

    #[test]
    fn add_no_default_and_without_path_are_off_unless_given() {
        let matches = rig_app()
            .try_get_matches_from(["rig", "add", "4.6.1"])
            .unwrap();
        let (_name, sub) = matches.subcommand().unwrap();
        assert!(!sub.get_flag("no-default"));

        let matches = rig_app()
            .try_get_matches_from(["rig", "add", "--no-default", "4.6.1"])
            .unwrap();
        let (_name, sub) = matches.subcommand().unwrap();
        assert!(sub.get_flag("no-default"));
        assert!(!sub.get_flag("without-path"));

        let matches = rig_app()
            .try_get_matches_from(["rig", "add", "--without-path", "4.6.1"])
            .unwrap();
        let (_name, sub) = matches.subcommand().unwrap();
        assert!(sub.get_flag("without-path"));
    }

    #[test]
    fn proj_lock_r_version_and_platform_take_comma_separated_lists() {
        let matches = rig_app()
            .try_get_matches_from([
                "rig",
                "proj",
                "lock",
                "-r",
                "4.5.0,4.6.1",
                "--platform",
                "macos,ubuntu-24.04",
            ])
            .unwrap();
        let (_name, sub) = matches.subcommand().unwrap();
        let (_name, sub) = sub.subcommand().unwrap();
        let r_versions: Vec<&String> = sub.get_many::<String>("r-version").unwrap().collect();
        let platforms: Vec<&String> = sub.get_many::<String>("platform").unwrap().collect();
        assert_eq!(r_versions, vec!["4.5.0", "4.6.1"]);
        assert_eq!(platforms, vec!["macos", "ubuntu-24.04"]);
    }

    #[test]
    fn proj_lock_upgrade_package_is_repeatable_and_comma_separated() {
        let matches = rig_app()
            .try_get_matches_from([
                "rig",
                "proj",
                "lock",
                "-P",
                "cli,glue",
                "--upgrade-package",
                "rlang@>= 1.1",
            ])
            .unwrap();
        let (_name, sub) = matches.subcommand().unwrap();
        let (_name, sub) = sub.subcommand().unwrap();
        let pkgs: Vec<&String> = sub.get_many::<String>("upgrade-package").unwrap().collect();
        assert_eq!(pkgs, vec!["cli", "glue", "rlang@>= 1.1"]);
    }

    #[test]
    fn proj_lock_upgrade_and_upgrade_package_conflict() {
        assert!(rig_app()
            .try_get_matches_from(["rig", "proj", "lock", "-U", "-P", "cli"])
            .is_err());
    }

    #[test]
    fn proj_repos_args() {
        let sub = |argv: &[&str]| -> ArgMatches {
            let matches = rig_app().try_get_matches_from(argv).unwrap();
            let (_, proj) = matches.subcommand().unwrap();
            let (_, sub) = proj.subcommand().unwrap();
            sub.clone()
        };
        let lock = sub(&["rig", "proj", "lock", "--index", "cran", "--no-index=bioc"]);
        let with: Vec<&String> = lock.get_many::<String>("with-repos").unwrap().collect();
        assert_eq!(with, vec!["cran"]);
        let without: Vec<&String> = lock.get_many::<String>("without-repos").unwrap().collect();
        assert_eq!(without, vec!["bioc"]);
        for cmd in ["deps", "tree", "sync"] {
            assert!(rig_app()
                .try_get_matches_from(["rig", "proj", cmd, "--without-repos"])
                .is_ok());
        }
        // A frozen sync takes `--with-repos`, to download from other
        // servers, but not `--without-repos`; `--locked` takes neither.
        assert!(rig_app()
            .try_get_matches_from([
                "rig",
                "proj",
                "sync",
                "--frozen",
                "--with-repos",
                "cran=https://x.org"
            ])
            .is_ok());
        assert!(rig_app()
            .try_get_matches_from(["rig", "proj", "sync", "--frozen", "--without-repos=cran"])
            .is_err());
        assert!(rig_app()
            .try_get_matches_from(["rig", "proj", "sync", "--locked", "--with-repos", "cran"])
            .is_err());
        let matches = rig_app()
            .try_get_matches_from(["rig", "pkg", "sync", "--index", "cran=https://x.org"])
            .unwrap();
        let (_, pkg) = matches.subcommand().unwrap();
        let (_, sync) = pkg.subcommand().unwrap();
        let with: Vec<&String> = sync.get_many::<String>("with-repos").unwrap().collect();
        assert_eq!(with, vec!["cran=https://x.org"]);

        // `rig proj add` only has `--with-repos`.
        let add = sub(&["rig", "proj", "add", "--index", "acme=https://x.org", "cli"]);
        let with: Vec<&String> = add.get_many::<String>("with-repos").unwrap().collect();
        assert_eq!(with, vec!["acme=https://x.org"]);
        assert!(rig_app()
            .try_get_matches_from(["rig", "proj", "add", "--without-repos", "cli"])
            .is_err());
    }

    #[test]
    fn run_upgrade_flags_are_for_scripts() {
        let matches = rig_app()
            .try_get_matches_from(["rig", "run", "-P", "cli", "script.R"])
            .unwrap();
        let (_name, sub) = matches.subcommand().unwrap();
        let pkgs: Vec<&String> = sub.get_many::<String>("upgrade-package").unwrap().collect();
        assert_eq!(pkgs, vec!["cli"]);
        assert!(rig_app()
            .try_get_matches_from(["rig", "run", "-U", "script.R"])
            .is_ok());
        assert!(rig_app()
            .try_get_matches_from(["rig", "run", "-U", "-e", "1"])
            .is_err());
    }

    #[test]
    fn proj_lock_add_platform_is_repeatable_and_comma_separated() {
        let matches = rig_app()
            .try_get_matches_from([
                "rig",
                "proj",
                "lock",
                "--add-platform",
                "ubuntu-24.04,linux-fedora-42",
                "--add-platform",
                "windows",
            ])
            .unwrap();
        let (_name, sub) = matches.subcommand().unwrap();
        let (_name, sub) = sub.subcommand().unwrap();
        let add_platforms: Vec<&String> = sub.get_many::<String>("add-platform").unwrap().collect();
        assert_eq!(
            add_platforms,
            vec!["ubuntu-24.04", "linux-fedora-42", "windows"]
        );
    }

    #[test]
    fn proj_sync_r_version_and_platform_are_single_valued() {
        let matches = rig_app()
            .try_get_matches_from([
                "rig",
                "proj",
                "sync",
                "-r",
                "4.6.1",
                "--platform",
                "macos-arm64",
            ])
            .unwrap();
        let (_name, sub) = matches.subcommand().unwrap();
        let (_name, sub) = sub.subcommand().unwrap();
        assert_eq!(sub.get_one::<String>("r-version").unwrap(), "4.6.1");
        assert_eq!(sub.get_one::<String>("platform").unwrap(), "macos-arm64");
    }

    #[test]
    fn proj_init_add_remove_take_a_script() {
        for cmd in [
            vec!["rig", "proj", "init", "--script", "a.R"],
            vec!["rig", "proj", "add", "--script", "a.R", "cli"],
            vec!["rig", "proj", "remove", "--script", "a.R", "cli"],
        ] {
            let matches = rig_app().try_get_matches_from(&cmd).unwrap();
            let (_name, sub) = matches.subcommand().unwrap();
            let (_name, sub) = sub.subcommand().unwrap();
            assert_eq!(
                sub.get_one::<String>("script").map(String::as_str),
                Some("a.R")
            );
        }
        // script blocks have no dependency groups
        assert!(rig_app()
            .try_get_matches_from(["rig", "proj", "add", "--script", "a.R", "--dev", "cli"])
            .is_err());
    }

    #[test]
    fn proj_lock_check_flag() {
        let matches = rig_app()
            .try_get_matches_from(["rig", "proj", "lock", "--check"])
            .unwrap();
        let (_name, sub) = matches.subcommand().unwrap();
        let (_name, sub) = sub.subcommand().unwrap();
        assert!(sub.get_flag("check"));
        assert!(rig_app()
            .try_get_matches_from(["rig", "proj", "lock", "--check", "--script", "a.R"])
            .is_ok());
        for extra in [&["--upgrade"][..], &["-r", "4.5"], &["--index", "cran"]] {
            let mut argv = vec!["rig", "proj", "lock", "--check"];
            argv.extend_from_slice(extra);
            assert!(rig_app().try_get_matches_from(argv).is_err());
        }
    }

    #[test]
    fn proj_sync_locked_flag() {
        let matches = rig_app()
            .try_get_matches_from(["rig", "proj", "sync", "--locked"])
            .unwrap();
        let (_name, sub) = matches.subcommand().unwrap();
        let (_name, sub) = sub.subcommand().unwrap();
        assert!(sub.get_flag("locked"));
        assert!(rig_app()
            .try_get_matches_from(["rig", "proj", "sync", "--locked", "--frozen"])
            .is_err());
        assert!(rig_app()
            .try_get_matches_from([
                "rig",
                "proj",
                "sync",
                "--locked",
                "--exclude-newer",
                "7 days"
            ])
            .is_err());
    }

    #[test]
    fn proj_sync_frozen_flag() {
        let matches = rig_app()
            .try_get_matches_from(["rig", "proj", "sync", "--frozen"])
            .unwrap();
        let (_name, sub) = matches.subcommand().unwrap();
        let (_name, sub) = sub.subcommand().unwrap();
        assert!(sub.get_flag("frozen"));
    }

    #[test]
    fn proj_sync_check_flag() {
        let matches = rig_app()
            .try_get_matches_from(["rig", "proj", "sync", "--frozen", "--check"])
            .unwrap();
        let (_name, sub) = matches.subcommand().unwrap();
        let (_name, sub) = sub.subcommand().unwrap();
        assert!(sub.get_flag("check"));
        assert!(sub.get_flag("frozen"));
        assert!(rig_app()
            .try_get_matches_from([
                "rig",
                "proj",
                "sync",
                "--check",
                "--exclude-newer",
                "7 days"
            ])
            .is_err());
        assert!(rig_app()
            .try_get_matches_from(["rig", "proj", "sync", "--check", "--with-repos", "bioc"])
            .is_err());
    }

    #[test]
    fn pkg_sync_args() {
        let sync = |extra: &[&str]| {
            let mut argv = vec!["rig", "pkg", "sync"];
            argv.extend_from_slice(extra);
            rig_app().try_get_matches_from(argv)
        };

        let matches = sync(&["a.lock", "--library", "lib"]).unwrap();
        let (_name, sub) = matches.subcommand().unwrap();
        let (_name, sub) = sub.subcommand().unwrap();
        assert_eq!(sub.get_one::<String>("lockfile").unwrap(), "a.lock");
        assert_eq!(sub.get_one::<String>("library").unwrap(), "lib");

        // The lock file and the library are both optional.
        let matches = sync(&[]).unwrap();
        let (_name, sub) = matches.subcommand().unwrap();
        let (_name, sub) = sub.subcommand().unwrap();
        assert!(sub.get_one::<String>("lockfile").is_none());
        assert!(sub.get_one::<String>("library").is_none());
        assert!(sync(&["-l", "lib", "--no-dev", "--group", "test", "--dry-run"]).is_ok());

        // The lock file is used as it is, and nothing is ever removed.
        for flag in ["--frozen", "--locked", "--inexact", "--exclude-newer"] {
            assert!(sync(&["a.lock", flag]).is_err(), "{}", flag);
        }
    }

    #[test]
    fn proj_sync_has_no_library_or_lockfile() {
        for flag in ["--library", "--lockfile"] {
            assert!(rig_app()
                .try_get_matches_from(["rig", "proj", "sync", flag, "x"])
                .is_err());
        }
    }

    #[test]
    fn proj_sync_group_flag_is_repeatable_and_comma_separated() {
        let matches = rig_app()
            .try_get_matches_from([
                "rig",
                "proj",
                "sync",
                "--group",
                "dev",
                "--group",
                "test,docs",
            ])
            .unwrap();
        let (_name, sub) = matches.subcommand().unwrap();
        let (_name, sub) = sub.subcommand().unwrap();
        let groups: Vec<&String> = sub.get_many::<String>("group").unwrap().collect();
        assert_eq!(groups, vec!["dev", "test", "docs"]);
    }

    #[test]
    fn proj_sync_extra_flag_is_repeatable_and_comma_separated() {
        let matches = rig_app()
            .try_get_matches_from([
                "rig", "proj", "sync", "--extra", "viz", "--extra", "db,plot",
            ])
            .unwrap();
        let (_name, sub) = matches.subcommand().unwrap();
        let (_name, sub) = sub.subcommand().unwrap();
        let extras: Vec<&String> = sub.get_many::<String>("extra").unwrap().collect();
        assert_eq!(extras, vec!["viz", "db", "plot"]);
    }

    #[test]
    fn proj_sync_all_groups_and_all_extras_flags() {
        let matches = rig_app()
            .try_get_matches_from(["rig", "proj", "sync", "--all-groups", "--all-extras"])
            .unwrap();
        let (_name, sub) = matches.subcommand().unwrap();
        let (_name, sub) = sub.subcommand().unwrap();
        assert!(sub.get_flag("all-groups"));
        assert!(sub.get_flag("all-extras"));
    }

    #[test]
    fn proj_lock_no_longer_has_a_no_dev_flag() {
        let err = rig_app()
            .try_get_matches_from(["rig", "proj", "lock", "--no-dev"])
            .unwrap_err();
        assert_eq!(err.kind(), clap::error::ErrorKind::UnknownArgument);
    }

    #[test]
    fn test_rcmd_argv_keeps_rig_flags_before_cmd() {
        assert_eq!(
            rcmd(&[
                "rig",
                "run",
                "-r",
                "4.5.1",
                "--dry-run",
                "--cmd",
                "check",
                "--help"
            ]),
            [
                "rig",
                "run",
                "-r",
                "4.5.1",
                "--dry-run",
                "--cmd",
                "--",
                "check",
                "--help"
            ]
        );
    }

    #[test]
    fn test_rcmd_argv_explicit_separator() {
        assert_eq!(
            rcmd(&["rig", "run", "--cmd", "--", "check", "."]),
            ["rig", "run", "--cmd", "--", "check", "."]
        );
    }

    #[test]
    fn test_rcmd_argv_no_arguments_after_cmd() {
        assert_eq!(rcmd(&["rig", "run", "--cmd"]), ["rig", "run", "--cmd"]);
    }

    #[test]
    fn test_rcmd_argv_only_first_cmd() {
        assert_eq!(
            rcmd(&["rig", "run", "--cmd", "check", "--cmd", "x"]),
            ["rig", "run", "--cmd", "--", "check", "--cmd", "x"]
        );
    }

    #[test]
    fn test_run_cmd_args() {
        let m = rig_app()
            .try_get_matches_from(rcmd_argv(
                [
                    "rig",
                    "run",
                    "--dry-run",
                    "--cmd",
                    "check",
                    "--no-manual",
                    ".",
                ]
                .iter()
                .map(OsString::from),
            ))
            .unwrap();
        let run = m.subcommand_matches("run").unwrap();
        assert!(run.get_flag("cmd"));
        assert!(run.get_flag("dry-run"));
        let cmdargs: Vec<&String> = run.get_many::<String>("command").unwrap().collect();
        assert_eq!(cmdargs, ["check", "--no-manual", "."]);
    }

    fn split(argv: &[&str]) -> (Vec<String>, Vec<String>) {
        let (out, r_args) = split_run_args(argv.iter().map(OsString::from));
        let out = out
            .iter()
            .map(|x| x.to_string_lossy().into_owned())
            .collect();
        (out, r_args)
    }

    #[test]
    fn test_split_run_args_no_separator() {
        let (out, r_args) = split(&["rig", "run", "-e", "1+1"]);
        assert_eq!(out, ["rig", "run", "-e", "1+1"]);
        assert!(r_args.is_empty());
    }

    #[test]
    fn test_split_run_args_bare() {
        let (out, r_args) = split(&["rig", "run", "--", "--vanilla", "--no-save"]);
        assert_eq!(out, ["rig", "run"]);
        assert_eq!(r_args, ["--vanilla", "--no-save"]);
    }

    #[test]
    fn test_split_run_args_with_app_and_own_args() {
        let (out, r_args) = split(&["rig", "run", "report", "--format", "pdf", "--", "--vanilla"]);
        assert_eq!(out, ["rig", "run", "report", "--format", "pdf"]);
        assert_eq!(r_args, ["--vanilla"]);
    }

    #[test]
    fn test_split_run_args_with_eval() {
        let (out, r_args) = split(&["rig", "run", "-e", "1+1", "--", "--vanilla"]);
        assert_eq!(out, ["rig", "run", "-e", "1+1"]);
        assert_eq!(r_args, ["--vanilla"]);
    }

    #[test]
    fn test_is_r_script_file() {
        let dir = tempfile::tempdir().unwrap();
        let upper = dir.path().join("a.R");
        let lower = dir.path().join("b.r");
        let other = dir.path().join("c.Rmd");
        let shebang = dir.path().join("d");
        let plain = dir.path().join("e");
        let short = dir.path().join("f");
        for f in [&upper, &lower, &other, &plain] {
            std::fs::write(f, "1\n").unwrap();
        }
        std::fs::write(&shebang, "#!/usr/bin/env -S rig run\n1\n").unwrap();
        std::fs::write(&short, "#").unwrap();
        assert!(is_r_script_file(upper.to_str().unwrap()));
        assert!(is_r_script_file(lower.to_str().unwrap()));
        assert!(is_r_script_file(shebang.to_str().unwrap()));
        assert!(!is_r_script_file(other.to_str().unwrap()));
        assert!(!is_r_script_file(plain.to_str().unwrap()));
        assert!(!is_r_script_file(short.to_str().unwrap()));
        assert!(!is_r_script_file(
            dir.path().join("missing.R").to_str().unwrap()
        ));
        assert!(!is_r_script_file(dir.path().to_str().unwrap()));
    }

    // A directory with an `s.R` script and an `s` script without an
    // extension, but with a `#!` line.
    fn script_dir() -> (tempfile::TempDir, String, String) {
        let dir = tempfile::tempdir().unwrap();
        let r = dir.path().join("s.R");
        let sh = dir.path().join("s");
        std::fs::write(&r, "1\n").unwrap();
        std::fs::write(&sh, "#!/usr/bin/env -S rig run\n1\n").unwrap();
        let r = r.to_string_lossy().into_owned();
        let sh = sh.to_string_lossy().into_owned();
        (dir, r, sh)
    }

    #[test]
    fn test_split_run_args_script_args() {
        let (_dir, r, _) = script_dir();
        let (out, r_args) = split(&["rig", "run", &r, "a", "--foo", "-x"]);
        assert_eq!(out, ["rig", "run", &r, "--", "a", "--foo", "-x"]);
        assert!(r_args.is_empty());
    }

    #[test]
    fn test_split_run_args_cache_dir_before_run() {
        let (_dir, r, _) = script_dir();
        let (out, _) = split(&["rig", "--cache-dir", "/tmp/c", "run", &r, "--help"]);
        assert_eq!(
            out,
            ["rig", "--cache-dir", "/tmp/c", "run", &r, "--", "--help"]
        );
        let (out, _) = split(&["rig", "--cache-dir=/tmp/c", "run", &r, "--help"]);
        assert_eq!(
            out,
            ["rig", "--cache-dir=/tmp/c", "run", &r, "--", "--help"]
        );
    }

    #[test]
    fn test_split_run_args_cache_dir_after_run() {
        let (_dir, r, _) = script_dir();
        let (out, _) = split(&["rig", "run", "--cache-dir", &r, &r, "--help"]);
        assert_eq!(out, ["rig", "run", "--cache-dir", &r, &r, "--", "--help"]);
        let (out, r_args) = split(&["rig", "run", "--cache-dir", "/tmp/c", "--", "--vanilla"]);
        assert_eq!(out, ["rig", "run", "--cache-dir", "/tmp/c"]);
        assert_eq!(r_args, ["--vanilla"]);
    }

    #[test]
    fn test_split_run_args_script_gets_separator() {
        let (_dir, r, _) = script_dir();
        let (out, r_args) = split(&["rig", "run", &r, "a", "--", "b"]);
        assert_eq!(out, ["rig", "run", &r, "--", "a", "--", "b"]);
        assert!(r_args.is_empty());
    }

    #[test]
    fn test_split_run_args_shebang_script() {
        let (_dir, _, sh) = script_dir();
        let (out, r_args) = split(&["rig", "run", &sh, "--help"]);
        assert_eq!(out, ["rig", "run", &sh, "--", "--help"]);
        assert!(r_args.is_empty());
    }

    #[test]
    fn test_split_run_args_script_flag() {
        let (_dir, _, sh) = script_dir();
        let (out, _) = split(&["rig", "run", "-f", &sh, "a", "--help"]);
        assert_eq!(out, ["rig", "run", "-f", &sh, "--", "a", "--help"]);
        let opt = format!("--script={}", sh);
        let (out, _) = split(&["rig", "run", &opt, "-r", "4.4"]);
        assert_eq!(out, ["rig", "run", &opt, "--", "-r", "4.4"]);
    }

    #[test]
    fn test_split_run_args_rig_options_before_script() {
        let (_dir, r, _) = script_dir();
        let (out, _) = split(&[
            "rig",
            "--user",
            "run",
            "-r",
            "4.4",
            "--rscript",
            &r,
            "--dry-run",
        ]);
        assert_eq!(
            out,
            [
                "rig",
                "--user",
                "run",
                "-r",
                "4.4",
                "--rscript",
                &r,
                "--",
                "--dry-run"
            ]
        );
        // `-e` takes a value, which is not a script, even if it names a file.
        let (out, r_args) = split(&["rig", "run", "-e", &r, "--", "--vanilla"]);
        assert_eq!(out, ["rig", "run", "-e", &r]);
        assert_eq!(r_args, ["--vanilla"]);
    }

    #[test]
    fn test_split_run_args_script_only_first_positional() {
        // The arguments of an app are not scripts.
        let (_dir, r, _) = script_dir();
        let (out, r_args) = split(&["rig", "run", "myapp", &r, "--", "--vanilla"]);
        assert_eq!(out, ["rig", "run", "myapp", &r]);
        assert_eq!(r_args, ["--vanilla"]);
    }

    #[test]
    fn test_run_script_args() {
        let (_dir, r, sh) = script_dir();
        let matches = |argv: &[&str]| {
            let (out, _) = split(argv);
            rig_app().try_get_matches_from(out).unwrap()
        };
        let m = matches(&["rig", "run", &r, "a", "--dry-run", "--", "-x"]);
        let run = m.subcommand_matches("run").unwrap();
        assert!(!run.get_flag("dry-run"));
        let cmdargs: Vec<&String> = run.get_many::<String>("command").unwrap().collect();
        assert_eq!(cmdargs, [&r, "a", "--dry-run", "--", "-x"]);

        let m = matches(&["rig", "run", "--dry-run", "-f", &sh, "--help"]);
        let run = m.subcommand_matches("run").unwrap();
        assert!(run.get_flag("dry-run"));
        assert_eq!(run.get_one::<String>("script"), Some(&sh));
        let cmdargs: Vec<&String> = run.get_many::<String>("command").unwrap().collect();
        assert_eq!(cmdargs, ["--help"]);
    }

    #[test]
    fn test_split_run_args_tool_untouched() {
        // `rig tool run` gets its arguments as typed, `--` and `--cmd`
        // included, clap passes them to the tool.
        let argv = ["rig", "tool", "run", "bin:pandoc", "--", "--version"];
        let (out, r_args) = split(&argv);
        assert_eq!(out, argv);
        assert!(r_args.is_empty());
        let argv = ["rig", "--cache-dir", "/c", "tool", "run", "bin:x", "--cmd"];
        let (out, r_args) = split(&argv);
        assert_eq!(out, argv);
        assert!(r_args.is_empty());
    }

    #[test]
    fn test_tool_run_args() {
        let m = rig_app()
            .try_get_matches_from(["rig", "tool", "run", "bin:pandoc", "--version", "-o", "x"])
            .unwrap();
        let (_, tool) = m.subcommand().unwrap();
        let (_, run) = tool.subcommand().unwrap();
        assert_eq!(run.get_one::<String>("command").unwrap(), "bin:pandoc");
        let args: Vec<&String> = run.get_many::<String>("args").unwrap().collect();
        assert_eq!(args, ["--version", "-o", "x"]);

        let m = rig_app()
            .try_get_matches_from([
                "rig",
                "tool",
                "run",
                "--isolated",
                "--from",
                "bin:quarto",
                "quarto",
                "--",
                "--help",
            ])
            .unwrap();
        let (_, tool) = m.subcommand().unwrap();
        let (_, run) = tool.subcommand().unwrap();
        assert!(run.get_flag("isolated"));
        assert_eq!(run.get_one::<String>("from").unwrap(), "bin:quarto");
        assert_eq!(run.get_one::<String>("command").unwrap(), "quarto");
        let args: Vec<&String> = run.get_many::<String>("args").unwrap().collect();
        assert_eq!(args, ["--help"]);
    }

    #[test]
    fn test_split_run_args_cmd_untouched() {
        // Any `--cmd` in the argv delegates entirely to `rcmd_argv()`, and no
        // raw R args are extracted, even if the user also typed a `--`.
        let (out, r_args) = split(&["rig", "run", "--cmd", "check", "--no-manual", "."]);
        assert_eq!(
            out,
            ["rig", "run", "--cmd", "--", "check", "--no-manual", "."]
        );
        assert!(r_args.is_empty());

        let (out, r_args) = split(&["rig", "run", "--cmd", "check", "--", "--no-manual", "."]);
        assert_eq!(
            out,
            [
                "rig",
                "run",
                "--cmd",
                "--",
                "check",
                "--",
                "--no-manual",
                "."
            ]
        );
        assert!(r_args.is_empty());
    }

    // The `rig system dirs` family. These tests run on every platform, so they
    // are also the guard that the items that are merely *hidden* off Windows
    // stay defined everywhere.

    fn sysargs(argv: &[&str]) -> ArgMatches {
        let m = rig_app().try_get_matches_from(argv).unwrap();
        m.subcommand_matches("system").unwrap().to_owned()
    }

    #[test]
    fn test_system_dirs_args() {
        let m = sysargs(&["rig", "system", "dirs"]);
        let dirs = m.subcommand_matches("dirs").unwrap();
        assert!(!dirs.get_flag("json"));

        let m = sysargs(&["rig", "system", "dirs", "--json"]);
        assert!(m.subcommand_matches("dirs").unwrap().get_flag("json"));

        // The global --json also works, and must precede the subcommand.
        let m = rig_app()
            .try_get_matches_from(["rig", "--json", "system", "dirs"])
            .unwrap();
        assert!(m.get_flag("json"));
    }

    #[test]
    fn test_system_dirs_selectors() {
        let selectors = [
            "r",
            "rtools",
            "binary",
            "app-data",
            "data",
            "fonts",
            "cache",
            "log",
            "library-root",
        ];
        for sel in selectors {
            // `--rtools` is hidden off Windows and `--fonts` off Linux, but
            // they must still parse, so that scripts can call them
            // unconditionally.
            let m = sysargs(&["rig", "system", "dirs", &format!("--{}", sel)]);
            let dirs = m.subcommand_matches("dirs").unwrap();
            assert!(dirs.get_flag(sel), "--{} is not set", sel);
            // Setting one must not set any of the others.
            for other in selectors {
                assert_eq!(dirs.get_flag(other), other == sel);
            }
        }

        // --logs is an alias of --log.
        let m = sysargs(&["rig", "system", "dirs", "--logs"]);
        assert!(m.subcommand_matches("dirs").unwrap().get_flag("log"));

        // The selectors are mutually exclusive.
        assert!(rig_app()
            .try_get_matches_from(["rig", "system", "dirs", "--r", "--binary"])
            .is_err());
    }

    #[test]
    fn test_system_dirs_arch() {
        // --arch is hidden off Windows, but always defined.
        let m = sysargs(&["rig", "system", "dirs", "--arch", "aarch64"]);
        let dirs = m.subcommand_matches("dirs").unwrap();
        assert_eq!(dirs.get_one::<String>("arch"), Some(&"aarch64".to_string()));

        let m = sysargs(&["rig", "system", "dirs", "-a", "arm64"]);
        let dirs = m.subcommand_matches("dirs").unwrap();
        assert_eq!(dirs.get_one::<String>("arch"), Some(&"arm64".to_string()));

        // No default value: an empty one would fail the value parser on Linux.
        let m = sysargs(&["rig", "system", "dirs"]);
        let dirs = m.subcommand_matches("dirs").unwrap();
        assert_eq!(dirs.get_one::<String>("arch"), None);

        assert!(rig_app()
            .try_get_matches_from(["rig", "system", "dirs", "--arch", "amd64"])
            .is_err());
    }

    #[test]
    fn test_pkg_search_args() {
        let m = rig_app()
            .try_get_matches_from(["rig", "pkg", "search", "permutation", "test"])
            .unwrap();
        let search = m
            .subcommand_matches("pkg")
            .unwrap()
            .subcommand_matches("search")
            .unwrap();
        let query: Vec<&String> = search.get_many::<String>("query").unwrap().collect();
        assert_eq!(query, ["permutation", "test"]);
        assert!(!search.get_flag("short"));
        assert!(!search.get_flag("json"));
        assert_eq!(search.get_one::<u32>("from"), Some(&1));
        assert_eq!(search.get_one::<u32>("size"), None);

        let m = rig_app()
            .try_get_matches_from([
                "rig", "pkg", "search", "cli", "-s", "--from", "11", "-n", "5", "--json",
            ])
            .unwrap();
        let search = m
            .subcommand_matches("pkg")
            .unwrap()
            .subcommand_matches("search")
            .unwrap();
        assert!(search.get_flag("short"));
        assert!(search.get_flag("json"));
        assert_eq!(search.get_one::<u32>("from"), Some(&11));
        assert_eq!(search.get_one::<u32>("size"), Some(&5));

        // A query is required, and --from starts at 1.
        assert!(rig_app()
            .try_get_matches_from(["rig", "pkg", "search"])
            .is_err());
        assert!(rig_app()
            .try_get_matches_from(["rig", "pkg", "search", "cli", "--from", "0"])
            .is_err());
    }

    #[test]
    fn test_repos_edit_args() {
        let sub = |args: &[&str], name: &str| {
            let m = rig_app().try_get_matches_from(args).unwrap();
            m.subcommand_matches("repos")
                .unwrap()
                .subcommand_matches(name)
                .unwrap()
                .clone()
        };

        let add = sub(
            &[
                "rig",
                "repos",
                "add",
                "acme",
                "https://cran.acme.com",
                "--title",
                "Acme",
            ],
            "add",
        );
        assert_eq!(add.get_one::<String>("name").unwrap(), "acme");
        assert_eq!(
            add.get_one::<String>("url").unwrap(),
            "https://cran.acme.com"
        );
        assert_eq!(add.get_one::<String>("title").unwrap(), "Acme");
        assert!(!add.get_flag("enable"));

        let add = sub(
            &[
                "rig",
                "repos",
                "add",
                "acme",
                "https://x",
                "--enable",
                "-r",
                "4.5",
                "-r",
                "4.4",
            ],
            "add",
        );
        assert!(add.get_flag("enable"));
        let vers: Vec<&String> = add.get_many::<String>("r-version").unwrap().collect();
        assert_eq!(vers, vec!["4.5", "4.4"]);

        // -r and --all-versions only make sense with --enable.
        assert!(rig_app()
            .try_get_matches_from(["rig", "repos", "add", "acme", "https://x", "-r", "4.5"])
            .is_err());

        let enable = sub(
            &["rig", "repos", "enable", "bioconductor", "acme"],
            "enable",
        );
        let names: Vec<&String> = enable.get_many::<String>("name").unwrap().collect();
        assert_eq!(names, vec!["bioconductor", "acme"]);
        assert!(!enable.get_flag("all-versions"));

        let disable = sub(
            &["rig", "repos", "disable", "p3m", "--all-versions"],
            "disable",
        );
        assert!(disable.get_flag("all-versions"));
        assert!(rig_app()
            .try_get_matches_from([
                "rig",
                "repos",
                "disable",
                "p3m",
                "--all-versions",
                "-r",
                "4.5"
            ])
            .is_err());
        assert!(rig_app()
            .try_get_matches_from(["rig", "repos", "enable"])
            .is_err());

        let rm = sub(&["rig", "repos", "rm", "acme"], "rm");
        assert_eq!(rm.get_one::<String>("name").unwrap(), "acme");
    }

    #[test]
    fn test_repos_status_args() {
        let m = rig_app()
            .try_get_matches_from(["rig", "repos", "status"])
            .unwrap();
        let repos = m.subcommand_matches("repos").unwrap();
        let status = repos.subcommand_matches("status").unwrap();
        assert!(!status.get_flag("json"));
        assert!(!status.get_flag("all"));
        assert!(!status.get_flag("raw"));
        assert_eq!(status.get_one::<String>("r-version"), None);

        let m = rig_app()
            .try_get_matches_from(["rig", "repos", "status", "--all", "--raw", "-r", "4.4.1"])
            .unwrap();
        let status = m
            .subcommand_matches("repos")
            .unwrap()
            .subcommand_matches("status")
            .unwrap();
        assert!(status.get_flag("all"));
        assert!(status.get_flag("raw"));
        assert_eq!(
            status.get_one::<String>("r-version"),
            Some(&"4.4.1".to_string())
        );

        // --json works at all three levels.
        let m = rig_app()
            .try_get_matches_from(["rig", "repos", "status", "--json"])
            .unwrap();
        assert!(m
            .subcommand_matches("repos")
            .unwrap()
            .subcommand_matches("status")
            .unwrap()
            .get_flag("json"));

        let m = rig_app()
            .try_get_matches_from(["rig", "repos", "--json", "status"])
            .unwrap();
        assert!(m.subcommand_matches("repos").unwrap().get_flag("json"));

        let m = rig_app()
            .try_get_matches_from(["rig", "--json", "repos", "status"])
            .unwrap();
        assert!(m.get_flag("json"));
    }

    #[test]
    fn test_ppm_new_args() {
        let sub = |argv: &[&str], name: &str| -> ArgMatches {
            let m = rig_app().try_get_matches_from(argv).unwrap();
            let ppm = m.subcommand_matches("ppm").unwrap();
            let parent = if argv[2] == "pkg" {
                ppm.subcommand_matches("pkg").unwrap()
            } else {
                ppm
            };
            parent.subcommand_matches(name).unwrap().clone()
        };
        let m = sub(
            &[
                "rig",
                "ppm",
                "pkg",
                "list",
                "--repo",
                "bioconductor",
                "-s",
                "lima",
                "-n",
                "5",
                "-f",
                "name,title",
                "--bioc-version",
                "3.21",
            ],
            "list",
        );
        assert_eq!(m.get_one::<String>("repo").unwrap(), "bioconductor");
        assert_eq!(m.get_one::<String>("search").unwrap(), "lima");
        assert_eq!(m.get_one::<usize>("limit"), Some(&5));
        assert_eq!(m.get_one::<String>("bioc-version").unwrap(), "3.21");
        assert!(rig_app()
            .try_get_matches_from(["rig", "ppm", "pkg", "list", "--repo", "cran", "--source", "x",])
            .is_err());
        assert!(rig_app()
            .try_get_matches_from(["rig", "ppm", "pkg", "list", "-n", "lots"])
            .is_err());
        // The repository is an option, not a positional argument
        assert!(rig_app()
            .try_get_matches_from(["rig", "ppm", "pkg", "list", "cran"])
            .is_err());
        assert!(rig_app()
            .try_get_matches_from(["rig", "ppm", "pkg", "binaries", "dplyr"])
            .is_err());

        let m = sub(
            &[
                "rig",
                "ppm",
                "url",
                "--repo",
                "cran",
                "--snapshot",
                "2024-01-02",
                "-p",
                "current",
            ],
            "url",
        );
        assert_eq!(m.get_one::<String>("snapshot").unwrap(), "2024-01-02");
        assert_eq!(m.get_one::<String>("platform").unwrap(), "current");

        let m = sub(
            &["rig", "ppm", "snapshots", "--all", "--since", "2024-01-01"],
            "snapshots",
        );
        assert!(m.get_flag("all"));
        assert!(rig_app()
            .try_get_matches_from(["rig", "ppm", "snapshots", "--all", "-n", "3"])
            .is_err());

        let m = sub(
            &[
                "rig",
                "ppm",
                "pkg",
                "downloads",
                "a",
                "--days",
                "7",
                "--daily",
            ],
            "downloads",
        );
        assert_eq!(m.get_one::<u32>("days"), Some(&7));
        assert!(m.get_flag("daily"));
        assert!(rig_app()
            .try_get_matches_from(["rig", "ppm", "pkg", "downloads", "a", "--days", "0"])
            .is_err());

        let m = sub(
            &[
                "rig",
                "ppm",
                "pkg",
                "publish",
                "x.tar.gz",
                "--source",
                "s",
                "--binary",
                "--distro",
                "jammy",
                "--overwrite",
            ],
            "publish",
        );
        assert_eq!(m.get_one::<String>("path").unwrap(), "x.tar.gz");
        assert!(m.get_flag("binary") && m.get_flag("overwrite"));
        assert!(rig_app()
            .try_get_matches_from(["rig", "ppm", "pkg", "publish"])
            .is_err());

        let m = sub(&["rig", "ppm", "pkg", "vulns"], "vulns");
        assert!(m.get_many::<String>("package").is_none());
        let m = sub(&["rig", "ppm", "whoami", "--json"], "whoami");
        assert!(m.get_flag("json"));
    }

    #[test]
    fn test_ppm_args() {
        // Every subcommand `sc_ppm` dispatches on has to exist here, or the
        // dispatch bails out.
        for name in [
            "pkg",
            "builds",
            "build-log",
            "platforms",
            "r-versions",
            "repos",
            "snapshots",
            "sources",
            "status",
            "transactions",
            "url",
            "whoami",
        ] {
            let argv: Vec<&str> = match name {
                "builds" | "build-log" => vec!["rig", "ppm", name, "dplyr"],
                "pkg" => vec!["rig", "ppm", name, "list"],
                _ => vec!["rig", "ppm", name],
            };
            let m = rig_app().try_get_matches_from(argv).unwrap();
            assert!(
                m.subcommand_matches("ppm")
                    .unwrap()
                    .subcommand_matches(name)
                    .is_some(),
                "rig ppm {} did not parse",
                name
            );
        }
        // The same for `sc_ppm_pkg`
        for name in [
            "builds",
            "build-log",
            "downloads",
            "history",
            "info",
            "list",
            "publish",
            "vulns",
        ] {
            let argv: Vec<&str> = match name {
                "list" | "vulns" => vec!["rig", "ppm", "pkg", name],
                "publish" => vec!["rig", "ppm", "pkg", name, "--source", "internal"],
                _ => vec!["rig", "ppm", "pkg", name, "dplyr"],
            };
            let m = rig_app().try_get_matches_from(argv).unwrap();
            assert!(
                m.subcommand_matches("ppm")
                    .unwrap()
                    .subcommand_matches("pkg")
                    .unwrap()
                    .subcommand_matches(name)
                    .is_some(),
                "rig ppm pkg {} did not parse",
                name
            );
        }

        let m = rig_app()
            .try_get_matches_from(["rig", "ppm", "builds", "dplyr"])
            .unwrap();
        let builds = m
            .subcommand_matches("ppm")
            .unwrap()
            .subcommand_matches("builds")
            .unwrap();
        assert_eq!(
            builds.get_one::<String>("package"),
            Some(&"dplyr".to_string())
        );
        assert_eq!(builds.get_one::<String>("version"), None);
        assert!(!builds.get_flag("json"));

        // --version and its short form land in the same place.
        for argv in [
            ["rig", "ppm", "builds", "dplyr", "--version", "1.1.4"],
            ["rig", "ppm", "builds", "dplyr", "-v", "1.1.4"],
        ] {
            let m = rig_app().try_get_matches_from(argv).unwrap();
            let builds = m
                .subcommand_matches("ppm")
                .unwrap()
                .subcommand_matches("builds")
                .unwrap();
            assert_eq!(
                builds.get_one::<String>("version"),
                Some(&"1.1.4".to_string())
            );
        }

        // The package is required, and `ppm` alone is not a command.
        assert!(rig_app()
            .try_get_matches_from(["rig", "ppm", "builds"])
            .is_err());
        assert!(rig_app().try_get_matches_from(["rig", "ppm"]).is_err());

        // `build-log`: only the package is required; --platform, --arch,
        // --r-version and --version all default at the command level, not
        // in clap, since the defaults are detected at runtime.
        let m = rig_app()
            .try_get_matches_from(["rig", "ppm", "build-log", "dplyr"])
            .unwrap();
        let build_log = m
            .subcommand_matches("ppm")
            .unwrap()
            .subcommand_matches("build-log")
            .unwrap();
        assert_eq!(
            build_log.get_one::<String>("package"),
            Some(&"dplyr".to_string())
        );
        assert_eq!(build_log.get_one::<String>("platform"), None);
        assert_eq!(build_log.get_one::<String>("r-version"), None);
        assert_eq!(build_log.get_one::<String>("arch"), None);
        assert_eq!(build_log.get_one::<String>("version"), None);

        let m = rig_app()
            .try_get_matches_from([
                "rig",
                "ppm",
                "build-log",
                "dplyr",
                "--platform",
                "jammy",
                "--r-version",
                "4.5",
                "--arch",
                "arm64",
            ])
            .unwrap();
        let build_log = m
            .subcommand_matches("ppm")
            .unwrap()
            .subcommand_matches("build-log")
            .unwrap();
        assert_eq!(
            build_log.get_one::<String>("platform"),
            Some(&"jammy".to_string())
        );
        assert_eq!(
            build_log.get_one::<String>("r-version"),
            Some(&"4.5".to_string())
        );
        assert_eq!(
            build_log.get_one::<String>("arch"),
            Some(&"arm64".to_string())
        );

        assert!(rig_app()
            .try_get_matches_from(["rig", "ppm", "build-log"])
            .is_err());

        // `platforms` hides the retired targets unless asked.
        let platforms = |argv: &[&str]| {
            rig_app()
                .try_get_matches_from(argv.to_vec())
                .unwrap()
                .subcommand_matches("ppm")
                .unwrap()
                .subcommand_matches("platforms")
                .unwrap()
                .get_flag("all")
        };
        assert!(!platforms(&["rig", "ppm", "platforms"]));
        assert!(platforms(&["rig", "ppm", "platforms", "--all"]));

        // --json works at all three levels.
        let m = rig_app()
            .try_get_matches_from(["rig", "ppm", "status", "--json"])
            .unwrap();
        assert!(m
            .subcommand_matches("ppm")
            .unwrap()
            .subcommand_matches("status")
            .unwrap()
            .get_flag("json"));

        let m = rig_app()
            .try_get_matches_from(["rig", "ppm", "--json", "builds", "dplyr"])
            .unwrap();
        assert!(m.subcommand_matches("ppm").unwrap().get_flag("json"));

        let m = rig_app()
            .try_get_matches_from(["rig", "--json", "ppm", "url"])
            .unwrap();
        assert!(m.get_flag("json"));
    }
}
