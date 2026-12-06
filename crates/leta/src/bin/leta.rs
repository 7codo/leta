use std::io::{IsTerminal, Read};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use anyhow::{anyhow, Result};
use clap::{Parser, Subcommand};
use leta_config::{get_log_dir, get_socket_path, is_daemon_running, Config};
use leta_fs::{read_file_content, slice_lines, TextError};
use leta_output::*;
use leta_types::{DEFAULT_HEAD_LIMIT, *};
use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt};
use tokio::net::UnixStream;

static PROFILING_ENABLED: AtomicBool = AtomicBool::new(false);

fn profile_start(name: &str) -> (Instant, &str) {
    (Instant::now(), name)
}

fn profile_end((start, name): (Instant, &str)) {
    if PROFILING_ENABLED.load(Ordering::Relaxed) {
        let elapsed = start.elapsed();
        eprintln!(
            "[profile] {:>8.2}ms  {}",
            elapsed.as_secs_f64() * 1000.0,
            name
        );
    }
}

const MAIN_HELP: &str = r#"Leta (LSP Enabled Tools for Agents) is a command line LSP client. It can
quickly search for symbols across large code bases with regular expressions,
print full function and method bodies, find references, implementations,
subtypes, etc. It also has refactoring tools, like renaming symbols across the
entire code base.

`leta grep` can be much better than naive text search tools when you want to
understand a code base. Note that `leta grep` only exposes symbols that are
declared in its workspace, so use (rip)grep or other search tools when you're
looking for specific multi-symbol strings, puncuation, or library functions.

`leta files` is a good starting point when starting work on a project.

Use `leta show SYMBOL` to print the full body of a symbol. Use `leta refs
SYMBOL` to find all uses of a symbol. These two (and other) commands accept
`--context N` for surrounding lines.

Use `leta read PATH` to print a file or line range with line numbers. It does
not need a workspace or language server, which makes it useful for config,
documentation, and other files without symbols.

Use `leta replace SYMBOL` to replace a symbol definition with new source
read from stdin or a file.

Use `leta insert-before SYMBOL` or `leta insert-after SYMBOL` to add new
definitions next to an existing symbol.

Use `leta delete-lines PATH START [END]`, `leta insert-at-line PATH LINE`, and
`leta replace-lines PATH START [END]` for edits by line number instead of
symbol name.

Use `leta create file PATH` to create a new file from stdin, `--body`, or
`--file`, and `leta create dir PATH` to create directories. Missing parent
directories are created automatically.

Use `leta delete file PATH` and `leta delete dir [-r] PATH` to remove files and
directories, notifying any running language server.

See `leta COMMAND --help` for more documentation and command-specific options."#;

#[derive(Parser)]
#[command(name = "leta")]
#[command(about = MAIN_HELP)]
#[command(version)]
struct Cli {
    #[arg(long, global = true, help = "Output as JSON")]
    json: bool,

    #[arg(long, global = true, help = "Print timing information for profiling")]
    profile: bool,

    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    #[command(about = "Search for symbols matching a regex pattern.")]
    Grep {
        #[arg(help = "Regex pattern to match against symbol names")]
        pattern: String,
        #[arg(help = "Regex to filter file paths (e.g. '\\.py$', 'models/', 'test')")]
        path: Option<String>,
        #[arg(short = 'k', long, help = "Filter by kind (comma-separated)")]
        kind: Option<String>,
        #[arg(short = 'x', long, action = clap::ArgAction::Append, help = "Exclude pattern")]
        exclude: Vec<String>,
        #[arg(short = 'C', long, help = "Case-sensitive matching")]
        case_sensitive: bool,
        #[arg(short = 'N', long, default_value_t = DEFAULT_HEAD_LIMIT, help = "Maximum results (0 = unlimited)")]
        head: u32,
    },

    #[command(about = "Show source file tree with symbol and line counts.")]
    Files {
        #[arg(help = "Path to list")]
        path: Option<String>,
        #[arg(short = 'x', long, action = clap::ArgAction::Append, help = "Exclude pattern")]
        exclude: Vec<String>,
        #[arg(short = 'i', long, action = clap::ArgAction::Append, help = "Include default-excluded dirs")]
        include: Vec<String>,
        #[arg(short = 'f', long, help = "Filter files by regex pattern")]
        filter: Option<String>,
        #[arg(short = 'N', long, default_value_t = DEFAULT_HEAD_LIMIT, help = "Maximum files (0 = unlimited)")]
        head: u32,
    },

    #[command(about = "Print a file or line range with line numbers.")]
    Read {
        #[arg(help = "File to read")]
        path: String,
        #[arg(
            short = 's',
            long,
            default_value_t = 1,
            help = "First line to read (1-based)"
        )]
        start_line: u32,
        #[arg(short = 'e', long, help = "Last line to read (inclusive)")]
        end_line: Option<u32>,
        #[arg(short = 'N', long, default_value_t = DEFAULT_READ_HEAD_LIMIT, help = "Maximum lines (0 = unlimited)")]
        head: u32,
        #[arg(long, help = "Print selected lines without header or line numbers")]
        raw: bool,
    },

    #[command(about = "Print the definition of a symbol.")]
    Show {
        #[arg(help = "Symbol to show")]
        symbol: String,
        #[arg(short = 'n', long, default_value = "0", help = "Lines of context")]
        context: u32,
        #[arg(short = 'N', long, default_value_t = DEFAULT_HEAD_LIMIT, help = "Maximum lines (0 = unlimited)")]
        head: u32,
    },

    #[command(about = "Find all references to a symbol.")]
    Refs {
        #[arg(help = "Symbol to find references for")]
        symbol: String,
        #[arg(short = 'n', long, default_value = "0", help = "Lines of context")]
        context: u32,
        #[arg(short = 'N', long, default_value_t = DEFAULT_HEAD_LIMIT, help = "Maximum results (0 = unlimited)")]
        head: u32,
    },

    #[command(about = "Show call hierarchy for a symbol.")]
    Calls {
        #[arg(long, help = "Starting symbol (outgoing calls)")]
        from: Option<String>,
        #[arg(long, help = "Target symbol (incoming calls)")]
        to: Option<String>,
        #[arg(long, default_value = "3", help = "Maximum recursion depth")]
        max_depth: u32,
        #[arg(long, help = "Include stdlib/dependency calls")]
        include_non_workspace: bool,
        #[arg(short = 'N', long, default_value_t = DEFAULT_HEAD_LIMIT, help = "Maximum results (0 = unlimited)")]
        head: u32,
    },

    #[command(about = "Show workspace call graph.")]
    Graph {
        #[arg(long, help = "Include stdlib/dependency calls")]
        include_non_workspace: bool,
        #[arg(long, help = "Include symbols with no callers or callees")]
        include_orphans: bool,
        #[arg(short = 'x', long = "exclude-path", action = clap::ArgAction::Append, help = "Exclude paths matching regex")]
        exclude_path: Vec<String>,
        #[arg(short = 'i', long = "include-path", action = clap::ArgAction::Append, help = "Only include paths matching regex")]
        include_path: Vec<String>,
        #[arg(long, help = "Include test files (excluded by default)")]
        include_tests: bool,
        #[arg(
            long,
            help = "Call tree depth from roots (0 = roots only, 1 = roots + direct callees). Omit for all depths"
        )]
        depth: Option<u32>,
    },

    #[command(about = "Find implementations of an interface or abstract method.")]
    Implementations {
        #[arg(help = "Symbol to find implementations for")]
        symbol: String,
        #[arg(short = 'n', long, default_value = "0", help = "Lines of context")]
        context: u32,
        #[arg(short = 'N', long, default_value_t = DEFAULT_HEAD_LIMIT, help = "Maximum results (0 = unlimited)")]
        head: u32,
    },

    #[command(about = "Find direct supertypes of a type.")]
    Supertypes {
        #[arg(help = "Symbol to find supertypes for")]
        symbol: String,
        #[arg(short = 'n', long, default_value = "0", help = "Lines of context")]
        context: u32,
        #[arg(short = 'N', long, default_value_t = DEFAULT_HEAD_LIMIT, help = "Maximum results (0 = unlimited)")]
        head: u32,
    },

    #[command(about = "Find direct subtypes of a type.")]
    Subtypes {
        #[arg(help = "Symbol to find subtypes for")]
        symbol: String,
        #[arg(short = 'n', long, default_value = "0", help = "Lines of context")]
        context: u32,
        #[arg(short = 'N', long, default_value_t = DEFAULT_HEAD_LIMIT, help = "Maximum results (0 = unlimited)")]
        head: u32,
    },

    #[command(about = "Find declaration of a symbol.")]
    Declaration {
        #[arg(help = "Symbol to find declaration for")]
        symbol: String,
        #[arg(short = 'n', long, default_value = "0", help = "Lines of context")]
        context: u32,
        #[arg(short = 'N', long, default_value_t = DEFAULT_HEAD_LIMIT, help = "Maximum results (0 = unlimited)")]
        head: u32,
    },

    #[command(about = "Rename a symbol across the workspace.")]
    Rename {
        #[arg(help = "Symbol to rename")]
        symbol: String,
        #[arg(help = "New name")]
        new_name: String,
        #[arg(long, help = "Show what would change without writing")]
        dry_run: bool,
    },

    #[command(about = "Replace a symbol definition with new contents from stdin or a file.")]
    Replace {
        #[arg(help = "Symbol to replace")]
        symbol: String,
        #[arg(long, help = "Replacement text (inline)")]
        body: Option<String>,
        #[arg(
            long,
            conflicts_with = "body",
            help = "Read replacement from FILE ('-' reads stdin)"
        )]
        file: Option<String>,
        #[arg(long, help = "Allow changing the function/method signature")]
        no_check_signature: bool,
        #[arg(long, help = "Show what would change without writing")]
        dry_run: bool,
    },

    #[command(about = "Insert new source immediately before a symbol.")]
    InsertBefore {
        #[arg(help = "Symbol to insert before")]
        symbol: String,
        #[arg(long, help = "Text to insert (inline)")]
        body: Option<String>,
        #[arg(
            long,
            conflicts_with = "body",
            help = "Read text from FILE ('-' reads stdin)"
        )]
        file: Option<String>,
        #[arg(long, help = "Show what would change without writing")]
        dry_run: bool,
    },

    #[command(about = "Insert new source immediately after a symbol.")]
    InsertAfter {
        #[arg(help = "Symbol to insert after")]
        symbol: String,
        #[arg(long, help = "Text to insert (inline)")]
        body: Option<String>,
        #[arg(
            long,
            conflicts_with = "body",
            help = "Read text from FILE ('-' reads stdin)"
        )]
        file: Option<String>,
        #[arg(long, help = "Show what would change without writing")]
        dry_run: bool,
    },

    #[command(about = "Delete a range of lines within a file.")]
    DeleteLines {
        #[arg(help = "File to edit")]
        path: String,
        #[arg(help = "First line to delete (1-based)")]
        start: u32,
        #[arg(help = "Last line to delete (defaults to START)")]
        end: Option<u32>,
        #[arg(long, help = "Show what would change without writing")]
        dry_run: bool,
    },

    #[command(about = "Insert content at a given line in a file.")]
    InsertAtLine {
        #[arg(help = "File to edit")]
        path: String,
        #[arg(help = "Line to insert at (1-based)")]
        line: u32,
        #[arg(long, help = "Text to insert (inline)")]
        body: Option<String>,
        #[arg(
            long,
            conflicts_with = "body",
            help = "Read text from FILE ('-' reads stdin)"
        )]
        file: Option<String>,
        #[arg(long, help = "Show what would change without writing")]
        dry_run: bool,
    },

    #[command(about = "Replace a range of lines within a file with new content.")]
    ReplaceLines {
        #[arg(help = "File to edit")]
        path: String,
        #[arg(help = "First line to replace (1-based)")]
        start: u32,
        #[arg(help = "Last line to replace (defaults to START)")]
        end: Option<u32>,
        #[arg(long, help = "Replacement text (inline)")]
        body: Option<String>,
        #[arg(
            long,
            conflicts_with = "body",
            help = "Read text from FILE ('-' reads stdin)"
        )]
        file: Option<String>,
        #[arg(long, help = "Show what would change without writing")]
        dry_run: bool,
    },

    #[command(about = "Move/rename a file and update all imports.")]
    Mv {
        #[arg(help = "Old path")]
        old_path: String,
        #[arg(help = "New path")]
        new_path: String,
        #[arg(long, help = "Show what would change without moving")]
        dry_run: bool,
    },

    #[command(about = "Create files and directories.")]
    Create {
        #[command(subcommand)]
        command: CreateCommands,
    },

    #[command(about = "Delete files and directories.")]
    Delete {
        #[command(subcommand)]
        command: DeleteCommands,
    },

    #[command(about = "Manage workspaces.")]
    Workspace {
        #[command(subcommand)]
        command: WorkspaceCommands,
    },

    #[command(about = "Manage the leta daemon.")]
    Daemon {
        #[command(subcommand)]
        command: DaemonCommands,
    },

    #[command(about = "Print config file location and contents.")]
    Config,

    #[command(about = "Print help for all commands.")]
    HelpAll,
}

#[derive(Subcommand)]
enum DaemonCommands {
    #[command(about = "Show current daemon state.")]
    Info {
        #[arg(long, help = "Show startup and indexing profiling data")]
        profile: bool,
    },
    #[command(about = "Restart the leta daemon.")]
    Restart,
    #[command(about = "Start the leta daemon.")]
    Start,
    #[command(about = "Stop the leta daemon.")]
    Stop,
}

#[derive(Subcommand)]
enum WorkspaceCommands {
    #[command(about = "Add a workspace for LSP operations.")]
    Add {
        #[arg(help = "Workspace root directory (default: current directory)")]
        path: Option<String>,
    },
    #[command(about = "Remove a workspace and stop its language servers.")]
    Remove {
        #[arg(help = "Workspace path (default: current directory)")]
        path: Option<String>,
    },
    #[command(about = "Restart the language server for a workspace.")]
    Restart {
        #[arg(help = "Workspace path (default: current directory)")]
        path: Option<String>,
    },
    #[command(about = "Show workspace info for current directory.")]
    Info,
}

#[derive(Subcommand)]
enum CreateCommands {
    #[command(about = "Create a new file from stdin, --body, or --file.")]
    File {
        #[arg(help = "File to create")]
        path: String,
        #[arg(long, help = "File content (inline)")]
        body: Option<String>,
        #[arg(
            long,
            conflicts_with = "body",
            help = "Read content from FILE ('-' reads stdin)"
        )]
        file: Option<String>,
        #[arg(long, help = "Overwrite the file if it already exists")]
        force: bool,
        #[arg(long, help = "Show what would change without writing")]
        dry_run: bool,
    },
    #[command(about = "Create a directory, including missing parents.")]
    Dir {
        #[arg(help = "Directory to create")]
        path: String,
        #[arg(long, help = "Show what would change without writing")]
        dry_run: bool,
    },
}

#[derive(Subcommand)]
enum DeleteCommands {
    #[command(about = "Delete a file and notify the language server.")]
    File {
        #[arg(help = "File to delete")]
        path: String,
        #[arg(long, help = "Do not error if the file is already missing")]
        force: bool,
        #[arg(long, help = "Show what would change without deleting")]
        dry_run: bool,
    },
    #[command(about = "Delete an empty directory or a directory tree.")]
    Dir {
        #[arg(help = "Directory to delete")]
        path: String,
        #[arg(
            short = 'r',
            long,
            help = "Remove the directory and all of its contents"
        )]
        recursive: bool,
        #[arg(long, help = "Do not error if the directory is already missing")]
        force: bool,
        #[arg(long, help = "Show what would change without deleting")]
        dry_run: bool,
    },
}

#[tokio::main]
async fn main() -> Result<()> {
    let total_start = profile_start("total");
    let cli = Cli::parse();

    if cli.profile {
        PROFILING_ENABLED.store(true, Ordering::Relaxed);
    }

    let result = match cli.command {
        Commands::Daemon { command } => handle_daemon_command(command).await,
        Commands::Workspace { command } => handle_workspace_command(command).await,
        Commands::Config => handle_config(),
        Commands::HelpAll => handle_help_all(),
        Commands::Read {
            path,
            start_line,
            end_line,
            head,
            raw,
        } => handle_read(cli.json, path, start_line, end_line, head, raw),
        Commands::Create {
            command: CreateCommands::Dir { path, dry_run },
        } => handle_create_dir(cli.json, path, dry_run),
        _ => {
            ensure_daemon_running().await?;
            let config = Config::load()?;

            match cli.command {
                Commands::Grep {
                    pattern,
                    path,
                    kind,
                    exclude,
                    case_sensitive,
                    head,
                } => {
                    handle_grep(
                        &config,
                        cli.json,
                        cli.profile,
                        GrepOptions {
                            pattern,
                            path,
                            kind,
                            exclude,
                            head,
                            case_sensitive,
                        },
                    )
                    .await
                }
                Commands::Files {
                    path,
                    exclude,
                    include,
                    filter,
                    head,
                } => {
                    handle_files(
                        &config,
                        cli.json,
                        cli.profile,
                        FilesOptions {
                            path,
                            exclude,
                            include,
                            filter,
                            head,
                        },
                    )
                    .await
                }
                Commands::Show {
                    symbol,
                    context,
                    head,
                } => handle_show(&config, cli.json, cli.profile, symbol, context, head).await,
                Commands::Refs {
                    symbol,
                    context,
                    head,
                } => handle_refs(&config, cli.json, symbol, context, head).await,
                Commands::Declaration {
                    symbol,
                    context,
                    head,
                } => handle_declaration(&config, cli.json, symbol, context, head).await,
                Commands::Implementations {
                    symbol,
                    context,
                    head,
                } => handle_implementations(&config, cli.json, symbol, context, head).await,
                Commands::Subtypes {
                    symbol,
                    context,
                    head,
                } => handle_subtypes(&config, cli.json, symbol, context, head).await,
                Commands::Supertypes {
                    symbol,
                    context,
                    head,
                } => handle_supertypes(&config, cli.json, symbol, context, head).await,
                Commands::Calls {
                    from,
                    to,
                    max_depth,
                    include_non_workspace,
                    head,
                } => {
                    handle_calls(
                        &config,
                        cli.json,
                        from,
                        to,
                        max_depth,
                        include_non_workspace,
                        head,
                    )
                    .await
                }
                Commands::Graph {
                    include_non_workspace,
                    include_orphans,
                    exclude_path,
                    include_path,
                    include_tests,
                    depth,
                } => {
                    handle_graph(
                        &config,
                        cli.json,
                        include_non_workspace,
                        include_orphans,
                        exclude_path,
                        include_path,
                        include_tests,
                        depth,
                    )
                    .await
                }
                Commands::Rename {
                    symbol,
                    new_name,
                    dry_run,
                } => handle_rename(&config, cli.json, symbol, new_name, dry_run).await,
                Commands::Replace {
                    symbol,
                    body,
                    file,
                    no_check_signature,
                    dry_run,
                } => {
                    handle_replace(
                        &config,
                        cli.json,
                        symbol,
                        body,
                        file,
                        no_check_signature,
                        dry_run,
                    )
                    .await
                }
                Commands::InsertBefore {
                    symbol,
                    body,
                    file,
                    dry_run,
                } => {
                    handle_insert(
                        &config,
                        cli.json,
                        symbol,
                        body,
                        file,
                        InsertPosition::Before,
                        dry_run,
                    )
                    .await
                }
                Commands::InsertAfter {
                    symbol,
                    body,
                    file,
                    dry_run,
                } => {
                    handle_insert(
                        &config,
                        cli.json,
                        symbol,
                        body,
                        file,
                        InsertPosition::After,
                        dry_run,
                    )
                    .await
                }
                Commands::DeleteLines {
                    path,
                    start,
                    end,
                    dry_run,
                } => handle_delete_lines(&config, cli.json, path, start, end, dry_run).await,
                Commands::InsertAtLine {
                    path,
                    line,
                    body,
                    file,
                    dry_run,
                } => {
                    handle_insert_at_line(&config, cli.json, path, line, body, file, dry_run).await
                }
                Commands::ReplaceLines {
                    path,
                    start,
                    end,
                    body,
                    file,
                    dry_run,
                } => {
                    handle_replace_lines(
                        &config,
                        cli.json,
                        path,
                        start..=end.unwrap_or(start),
                        body,
                        file,
                        dry_run,
                    )
                    .await
                }
                Commands::Mv {
                    old_path,
                    new_path,
                    dry_run,
                } => handle_mv(&config, cli.json, old_path, new_path, dry_run).await,
                Commands::Create {
                    command:
                        CreateCommands::File {
                            path,
                            body,
                            file,
                            force,
                            dry_run,
                        },
                } => handle_create_file(&config, cli.json, path, body, file, force, dry_run).await,
                Commands::Delete {
                    command:
                        DeleteCommands::File {
                            path,
                            force,
                            dry_run,
                        },
                } => handle_delete_file(&config, cli.json, path, force, dry_run).await,
                Commands::Delete {
                    command:
                        DeleteCommands::Dir {
                            path,
                            recursive,
                            force,
                            dry_run,
                        },
                } => {
                    handle_delete_dir(&config, cli.json, path, recursive, force, dry_run).await
                }
                _ => unreachable!(),
            }
        }
    };

    profile_end(total_start);
    result
}

fn handle_help_all() -> Result<()> {
    use clap::CommandFactory;

    let mut cmd = Cli::command();

    // Print main help
    cmd.write_long_help(&mut std::io::stdout())?;
    println!("\n");

    // Print help for each subcommand
    let subcommands: Vec<_> = cmd
        .get_subcommands()
        .map(|c| c.get_name().to_string())
        .collect();
    for name in subcommands {
        if name == "help-all" || name == "help" {
            continue;
        }
        let mut subcmd = Cli::command();
        if let Some(sub) = subcmd.find_subcommand_mut(&name) {
            println!(
                "━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━"
            );
            println!("leta {}", name);
            println!("━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━\n");
            sub.write_long_help(&mut std::io::stdout())?;
            println!("\n");
        }
    }

    Ok(())
}

fn handle_read(
    json_output: bool,
    path: String,
    start_line: u32,
    end_line: Option<u32>,
    head: u32,
    raw: bool,
) -> Result<()> {
    let profile_span = profile_start("read");
    let file_path = PathBuf::from(&path);

    if !file_path.exists() {
        return Err(anyhow!("File not found: {}", path));
    }

    let metadata =
        std::fs::metadata(&file_path).map_err(|e| anyhow!("Failed to read {}: {}", path, e))?;

    if metadata.is_dir() {
        return Err(anyhow!(
            "Not a file: {} (use `leta files {}` to list directories)",
            path,
            path
        ));
    }
    if !metadata.is_file() {
        return Err(anyhow!("Not a file: {}", path));
    }

    let content = read_file_content(&file_path).map_err(|e| match e {
        TextError::Utf8(_) => anyhow!(
            "File is not valid UTF-8 (binary files are not supported): {}",
            path
        ),
        other => anyhow!("Failed to read {}: {}", path, other),
    })?;

    let slice = slice_lines(&content, start_line, end_line, head).map_err(|e| anyhow!("{}", e))?;
    let display = display_path(&file_path, &path);

    let result = ReadResult::new(
        display.clone(),
        slice.start_line,
        slice.end_line,
        slice.total_lines,
        slice.content.clone(),
        slice.truncated,
        slice.next_start_line,
    );

    if json_output {
        println!("{}", serde_json::to_string_pretty(&result)?);
    } else if raw {
        if !result.content.is_empty() {
            println!("{}", result.content);
        }
        if result.truncated {
            let command_base = format!("leta read \"{}\"", display);
            eprintln!("{}", format_read_truncation(&result, head, &command_base));
        }
    } else {
        let command_base = format!("leta read \"{}\"", display);
        println!("{}", format_read_result(&result, head, &command_base));
    }

    profile_end(profile_span);
    Ok(())
}

fn handle_create_dir(json_output: bool, path: String, dry_run: bool) -> Result<()> {
    let dir_path = std::env::current_dir()?.join(&path);

    if dir_path.exists() {
        return Err(anyhow!("Path already exists: {}", path));
    }

    if !dry_run {
        std::fs::create_dir_all(&dir_path)
            .map_err(|e| anyhow!("Failed to create directory {}: {}", path, e))?;
    }

    let created_dirs = if dry_run {
        let mut count = 0;
        let mut current = dir_path.as_path();
        while !current.exists() {
            count += 1;
            match current.parent() {
                Some(parent) => current = parent,
                None => break,
            }
        }
        Some(count)
    } else {
        None
    };

    let result = CreateDirResult {
        created: !dry_run,
        path: display_path(&dir_path, &path),
        created_dirs,
        dry_run,
    };

    if json_output {
        println!("{}", serde_json::to_string_pretty(&result)?);
    } else {
        println!("{}", format_create_dir_result(&result));
    }
    Ok(())
}

fn display_path(file_path: &Path, original: &str) -> String {
    let canonical = file_path
        .canonicalize()
        .unwrap_or_else(|_| file_path.to_path_buf());

    if let Ok(cwd) = std::env::current_dir() {
        let cwd = cwd.canonicalize().unwrap_or(cwd);
        if let Ok(relative) = canonical.strip_prefix(&cwd) {
            return relative.to_string_lossy().to_string();
        }
    }

    original.to_string()
}

async fn ensure_daemon_running() -> Result<()> {
    let socket_path = get_socket_path();

    if can_connect_to_daemon(&socket_path).await {
        return Ok(());
    }

    let exe = std::env::current_exe()?;
    let daemon_exe = exe.parent().unwrap().join("leta-daemon");

    Command::new(&daemon_exe)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .envs(std::env::vars())
        .spawn()?;

    for _ in 0..100 {
        if can_connect_to_daemon(&socket_path).await {
            return Ok(());
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    Err(anyhow!("Failed to start daemon"))
}

async fn can_connect_to_daemon(socket_path: &std::path::Path) -> bool {
    if !socket_path.exists() {
        return false;
    }
    tokio::net::UnixStream::connect(socket_path).await.is_ok()
}

struct DaemonResponse {
    result: Value,
    profiling: Option<ProfilingData>,
}

async fn send_request(method: &str, params: Value) -> Result<Value> {
    send_request_with_profile(method, params, false)
        .await
        .map(|r| r.result)
}

fn display_profiling(profiling: Option<ProfilingData>) {
    if let Some(data) = profiling {
        eprintln!("\n{}", format_profiling_data(&data));
    }
}

fn merge_profiling(a: Option<ProfilingData>, b: Option<ProfilingData>) -> Option<ProfilingData> {
    match (a, b) {
        (None, None) => None,
        (Some(a), None) => Some(a),
        (None, Some(b)) => Some(b),
        (Some(mut a), Some(b)) => {
            a.functions.extend(b.functions);
            a.cache.symbol_hits += b.cache.symbol_hits;
            a.cache.symbol_misses += b.cache.symbol_misses;
            a.cache.hover_hits += b.cache.hover_hits;
            a.cache.hover_misses += b.cache.hover_misses;
            Some(a)
        }
    }
}

async fn send_streaming_request<F>(
    method: &str,
    params: Value,
    profile: bool,
    mut on_message: F,
) -> Result<StreamDone>
where
    F: FnMut(StreamMessage),
{
    let socket_path = get_socket_path();

    let mut stream =
        tokio::time::timeout(Duration::from_secs(5), UnixStream::connect(&socket_path))
            .await
            .map_err(|_| anyhow!("Timeout connecting to daemon"))??;

    let mut request = serde_json::to_vec(&json!({
        "method": method,
        "params": params,
        "profile": profile,
        "stream": true,
    }))?;
    request.push(b'\n');

    stream.write_all(&request).await?;

    let mut reader = tokio::io::BufReader::new(stream);
    let mut line = String::new();

    loop {
        line.clear();
        let n = tokio::time::timeout(Duration::from_secs(120), reader.read_line(&mut line))
            .await
            .map_err(|_| anyhow!("Timeout waiting for daemon response (method: {})", method))??;

        if n == 0 {
            return Err(anyhow!("Connection closed unexpectedly"));
        }

        let msg: StreamMessage = serde_json::from_str(&line)?;
        match &msg {
            StreamMessage::Done(done) => {
                return Ok(done.clone());
            }
            StreamMessage::Error { message } => {
                return Err(anyhow!("{}", message));
            }
            _ => {
                on_message(msg);
            }
        }
    }
}

async fn send_request_with_profile(
    method: &str,
    params: Value,
    profile: bool,
) -> Result<DaemonResponse> {
    let socket_path = get_socket_path();

    let mut stream =
        tokio::time::timeout(Duration::from_secs(5), UnixStream::connect(&socket_path))
            .await
            .map_err(|_| anyhow!("Timeout connecting to daemon"))??;

    let mut request = serde_json::to_vec(&json!({
        "method": method,
        "params": params,
        "profile": profile,
    }))?;
    request.push(b'\n');

    stream.write_all(&request).await?;
    stream.shutdown().await?;

    let mut response_data = Vec::new();
    tokio::time::timeout(
        Duration::from_secs(120),
        stream.read_to_end(&mut response_data),
    )
    .await
    .map_err(|_| anyhow!("Timeout waiting for daemon response (method: {})", method))??;

    let response: Value = serde_json::from_slice(&response_data)?;

    if let Some(error) = response.get("error").and_then(|e| e.as_str()) {
        if error.contains("Internal error") || error.to_lowercase().contains("internal error") {
            let log_dir = get_log_dir();
            let log_path = log_dir.join("daemon.log");
            let mut msg = error.to_string();

            if log_path.exists() {
                if let Ok(content) = std::fs::read_to_string(&log_path) {
                    let lines: Vec<&str> = content.lines().collect();
                    let tail: Vec<&str> = lines.iter().rev().take(15).rev().copied().collect();
                    msg.push_str("\n\nRecent daemon log:\n");
                    msg.push_str(&tail.join("\n"));
                }
            }
            msg.push_str(&format!("\n\nFull logs: {}", log_path.display()));
            return Err(anyhow!(msg));
        }
        return Err(anyhow!("{}", error));
    }

    let result = response.get("result").cloned().unwrap_or(Value::Null);
    let profiling: Option<ProfilingData> = response
        .get("profiling")
        .and_then(|p| serde_json::from_value(p.clone()).ok());

    Ok(DaemonResponse { result, profiling })
}

fn get_workspace_root(config: &Config) -> Result<PathBuf> {
    let cwd = std::env::current_dir()?;
    config
        .get_best_workspace_root(&cwd, Some(&cwd))
        .ok_or_else(|| anyhow!("No workspace found for current directory\nRun: leta workspace add"))
}

fn get_workspace_root_for_path(config: &Config, path: &Path) -> Result<PathBuf> {
    let cwd = std::env::current_dir()?;
    let path = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
    config
        .get_best_workspace_root(&path, Some(&cwd))
        .ok_or_else(|| {
            anyhow!(
                "No workspace found for {}\nRun: leta workspace add",
                path.display()
            )
        })
}

struct ResolveResult {
    resolved: ResolveSymbolResult,
    profiling: Option<ProfilingData>,
}

struct ResolveError {
    message: String,
    profiling: Option<ProfilingData>,
}

impl ResolveError {
    fn into_anyhow(self) -> anyhow::Error {
        anyhow!("{}", self.message)
    }
}

async fn resolve_symbol(
    symbol: &str,
    workspace_root: &Path,
    profile: bool,
) -> Result<ResolveResult, ResolveError> {
    let response = match send_request_with_profile(
        "resolve-symbol",
        json!({
            "workspace_root": workspace_root.to_string_lossy(),
            "symbol_path": symbol,
        }),
        profile,
    )
    .await
    {
        Ok(r) => r,
        Err(e) => {
            return Err(ResolveError {
                message: e.to_string(),
                profiling: None,
            })
        }
    };

    let resolved: ResolveSymbolResult = match serde_json::from_value(response.result) {
        Ok(r) => r,
        Err(e) => {
            return Err(ResolveError {
                message: e.to_string(),
                profiling: response.profiling,
            })
        }
    };

    if let Some(error) = &resolved.error {
        let mut msg = error.clone();
        if let Some(matches) = &resolved.matches {
            for m in matches {
                let container = m
                    .container
                    .as_ref()
                    .map(|c| format!(" in {}", c))
                    .unwrap_or_default();
                let kind = format!("[{}] ", m.kind);
                let detail = m
                    .detail
                    .as_ref()
                    .map(|d| format!(" ({})", d))
                    .unwrap_or_default();
                let ref_str = m.reference.as_deref().unwrap_or("");
                msg.push_str(&format!("\n  {}", ref_str));
                msg.push_str(&format!(
                    "\n    {}:{} {}{}{}{}",
                    m.path, m.line, kind, m.name, detail, container
                ));
            }
            if let Some(total) = resolved.total_matches {
                let shown = matches.len() as u32;
                if total > shown {
                    msg.push_str(&format!("\n  ... and {} more", total - shown));
                }
            }
        }
        return Err(ResolveError {
            message: msg,
            profiling: response.profiling,
        });
    }

    Ok(ResolveResult {
        resolved,
        profiling: response.profiling,
    })
}

async fn handle_daemon_command(command: DaemonCommands) -> Result<()> {
    match command {
        DaemonCommands::Start => {
            if is_daemon_running() {
                println!("Daemon already running");
            } else {
                ensure_daemon_running().await?;
                println!("Daemon started");
            }
        }
        DaemonCommands::Stop => {
            if !is_daemon_running() {
                println!("Daemon is not running");
            } else {
                send_request("shutdown", json!({})).await?;
                println!("Daemon stopped");
            }
        }
        DaemonCommands::Restart => {
            if is_daemon_running() {
                send_request("shutdown", json!({})).await?;
                for _ in 0..50 {
                    if !get_socket_path().exists() {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
            }
            ensure_daemon_running().await?;
            println!("Daemon restarted");
        }
        DaemonCommands::Info { profile } => {
            ensure_daemon_running().await?;
            let result = send_request(
                "describe-session",
                json!({
                    "include_profiling": profile,
                }),
            )
            .await?;
            let session: DescribeSessionResult = serde_json::from_value(result)?;
            println!("{}", format_describe_session_result(&session, profile));
        }
    }
    Ok(())
}

async fn handle_workspace_command(command: WorkspaceCommands) -> Result<()> {
    let config = Config::load()?;

    match command {
        WorkspaceCommands::Add { path } => {
            let workspace_root = if let Some(path) = path {
                PathBuf::from(path).canonicalize()?
            } else {
                let cwd = std::env::current_dir()?;
                let detected = leta_config::detect_workspace_root(&cwd);
                detected.unwrap_or(cwd)
            };

            ensure_daemon_running().await?;

            let result = send_request(
                "add-workspace",
                json!({
                    "workspace_root": workspace_root.to_string_lossy(),
                }),
            )
            .await?;

            let add_result: AddWorkspaceResult = serde_json::from_value(result)?;
            if add_result.added {
                println!("Added workspace: {}", add_result.workspace_root);
            } else {
                println!("Workspace already added: {}", add_result.workspace_root);
            }
        }
        WorkspaceCommands::Remove { path } => {
            let workspace_root = if let Some(path) = path {
                PathBuf::from(path).canonicalize()?
            } else {
                get_workspace_root(&config)?
            };

            ensure_daemon_running().await?;

            let result = send_request(
                "remove-workspace",
                json!({
                    "workspace_root": workspace_root.to_string_lossy(),
                }),
            )
            .await?;

            let _remove_result: RemoveWorkspaceResult = serde_json::from_value(result)?;
            println!("Removed workspace: {}", workspace_root.display());
        }
        WorkspaceCommands::Restart { path } => {
            let workspace_root = if let Some(path) = path {
                PathBuf::from(path).canonicalize()?
            } else {
                get_workspace_root(&config)?
            };

            ensure_daemon_running().await?;
            let result = send_request(
                "restart-workspace",
                json!({
                    "workspace_root": workspace_root.to_string_lossy(),
                }),
            )
            .await?;
            let restart: RestartWorkspaceResult = serde_json::from_value(result)?;
            println!("{}", format_restart_workspace_result(&restart));
        }
        WorkspaceCommands::Info => {
            let cwd = std::env::current_dir()?;
            match get_workspace_root(&config) {
                Ok(root) => {
                    println!("{}", root.display());
                }
                Err(_) => {
                    return Err(anyhow!(
                        "No workspace found for {}\nRun: leta workspace add",
                        cwd.display()
                    ));
                }
            }
        }
    }
    Ok(())
}

fn handle_config() -> Result<()> {
    let config_path = leta_config::get_config_path();
    println!("Config file: {}", config_path.display());
    println!();

    if config_path.exists() {
        println!("{}", std::fs::read_to_string(&config_path)?);
    } else {
        println!("(file does not exist, using defaults)");
    }
    Ok(())
}

struct GrepOptions {
    pattern: String,
    path: Option<String>,
    kind: Option<String>,
    exclude: Vec<String>,
    head: u32,
    case_sensitive: bool,
}

async fn handle_grep(
    config: &Config,
    json_output: bool,
    profile: bool,
    opts: GrepOptions,
) -> Result<()> {
    let GrepOptions {
        pattern,
        path,
        kind,
        exclude,
        head,
        case_sensitive,
    } = opts;
    if pattern.contains(' ') {
        eprintln!("Warning: Pattern contains a space. leta grep searches symbol names, not file contents.");
        eprintln!("  Use ripgrep for text search, or --kind/-k to filter by symbol type (e.g. -k function,class)");
    }

    let kinds: Option<Vec<String>> = kind
        .clone()
        .map(|k| k.split(',').map(|s| s.trim().to_string()).collect());

    let workspace_root = get_workspace_root(config)?;

    let request_params = json!({
        "workspace_root": workspace_root.to_string_lossy(),
        "pattern": pattern,
        "kinds": kinds,
        "case_sensitive": case_sensitive,
        "path_pattern": path,
        "exclude_patterns": exclude,
        "limit": head,
    });

    let build_command_base = || {
        let mut cmd_parts = vec![format!("leta grep \"{}\"", pattern)];
        if let Some(p) = &path {
            cmd_parts.push(format!("\"{}\"", p));
        }
        if let Some(k) = &kind {
            cmd_parts.push(format!("-k {}", k));
        }
        for ex in &exclude {
            cmd_parts.push(format!("-x \"{}\"", ex));
        }
        if case_sensitive {
            cmd_parts.push("-C".to_string());
        }
        cmd_parts.join(" ")
    };

    if json_output || profile {
        let response = send_request_with_profile("grep", request_params, profile).await?;

        let grep_result: GrepResult = serde_json::from_value(response.result)?;
        if json_output {
            println!("{}", serde_json::to_string_pretty(&grep_result)?);
        } else {
            let command_base = build_command_base();
            println!("{}", format_grep_result(&grep_result, head, &command_base));
        }
        display_profiling(response.profiling);
    } else {
        let mut count = 0u32;
        let done = send_streaming_request("grep", request_params, false, |msg| {
            if let StreamMessage::Symbol(sym) = msg {
                println!("{}", format_symbol_line(&sym));
                count += 1;
            }
        })
        .await?;

        if done.truncated {
            let command_base = build_command_base();
            println!(
                "\n[showing first {} results, use `{} --head {}` to show more, or `{} -N0` to show all]",
                count,
                command_base,
                count * 2,
                command_base
            );
        }

        if let Some(warning) = &done.warning {
            if count == 0 && warning.contains("failed to start") {
                return Err(anyhow!("{}", warning));
            }
            eprintln!("\nWarning: {}", warning);
        }
    }
    Ok(())
}

struct FilesOptions {
    path: Option<String>,
    exclude: Vec<String>,
    include: Vec<String>,
    filter: Option<String>,
    head: u32,
}

async fn handle_files(
    config: &Config,
    json_output: bool,
    profile: bool,
    opts: FilesOptions,
) -> Result<()> {
    let FilesOptions {
        path,
        exclude,
        include,
        filter,
        head,
    } = opts;
    let (workspace_root, subpath) = if let Some(ref path) = path {
        let target = PathBuf::from(path).canonicalize()?;
        let workspace_root = get_workspace_root_for_path(config, &target)?;
        (workspace_root, Some(target.to_string_lossy().to_string()))
    } else {
        (get_workspace_root(config)?, None)
    };

    if json_output || profile {
        // Use non-streaming path for JSON output or profiling
        let response = send_request_with_profile(
            "files",
            json!({
                "workspace_root": workspace_root.to_string_lossy(),
                "subpath": subpath,
                "exclude_patterns": exclude,
                "include_patterns": include,
                "filter_pattern": filter,
                "head": head,
            }),
            profile,
        )
        .await?;

        let files_result: FilesResult = serde_json::from_value(response.result)?;

        if json_output {
            println!("{}", serde_json::to_string_pretty(&files_result)?);
        } else {
            let mut cmd_parts = vec!["leta files".to_string()];
            if let Some(p) = &path {
                cmd_parts.push(format!("\"{}\"", p));
            }
            for ex in &exclude {
                cmd_parts.push(format!("-x \"{}\"", ex));
            }
            for inc in &include {
                cmd_parts.push(format!("-i \"{}\"", inc));
            }
            if let Some(f) = &filter {
                cmd_parts.push(format!("-f \"{}\"", f));
            }
            let command_base = cmd_parts.join(" ");
            println!(
                "{}",
                format_files_result(&files_result, head, &command_base)
            );
        }

        display_profiling(response.profiling);
    } else {
        // Use streaming path - print files immediately as they arrive
        let mut count = 0u32;
        let mut printer = FileTreePrinter::new();
        let done = send_streaming_request(
            "files",
            json!({
                "workspace_root": workspace_root.to_string_lossy(),
                "subpath": subpath,
                "exclude_patterns": exclude,
                "include_patterns": include,
                "filter_pattern": filter,
                "head": head,
            }),
            false,
            |msg| match msg {
                StreamMessage::File(file) => {
                    println!("{}", printer.format_file(&file));
                    count += 1;
                }
                StreamMessage::ExcludedDir { path } => {
                    println!("{}", printer.format_excluded_dir(&path));
                }
                _ => {}
            },
        )
        .await?;

        if done.truncated {
            let mut cmd_parts = vec!["leta files".to_string()];
            if let Some(p) = &path {
                cmd_parts.push(format!("\"{}\"", p));
            }
            for ex in &exclude {
                cmd_parts.push(format!("-x \"{}\"", ex));
            }
            for inc in &include {
                cmd_parts.push(format!("-i \"{}\"", inc));
            }
            if let Some(f) = &filter {
                cmd_parts.push(format!("-f \"{}\"", f));
            }
            let command_base = cmd_parts.join(" ");
            println!(
                "\n[showing first {} results, use `{} --head {}` to show more, or `{} -N0` to show all]",
                count,
                command_base,
                count * 2,
                command_base
            );
        }
    }
    Ok(())
}

fn format_profiling_data(data: &ProfilingData) -> String {
    leta_output::format_profiling(data)
}

async fn handle_show(
    config: &Config,
    json_output: bool,
    profile: bool,
    symbol: String,
    context: u32,
    head: u32,
) -> Result<()> {
    let workspace_root = get_workspace_root(config)?;
    let resolve_result = match resolve_symbol(&symbol, &workspace_root, profile).await {
        Ok(r) => r,
        Err(e) => {
            display_profiling(e.profiling);
            return Err(anyhow!("{}", e.message));
        }
    };
    let resolved = resolve_result.resolved;

    let response = send_request_with_profile(
        "show",
        json!({
            "path": resolved.path,
            "workspace_root": workspace_root.to_string_lossy(),
            "line": resolved.line,
            "column": resolved.column.unwrap_or(0),
            "context": context,
            "direct_location": true,
            "range_start_line": resolved.range_start_line,
            "range_end_line": resolved.range_end_line,
            "head": head,
            "symbol": symbol,
            "kind": resolved.kind,
        }),
        profile,
    )
    .await?;

    let show_result: ShowResult = serde_json::from_value(response.result)?;

    if json_output {
        println!("{}", serde_json::to_string_pretty(&show_result)?);
    } else {
        println!("{}", format_show_result(&show_result, head));
    }

    display_profiling(merge_profiling(
        resolve_result.profiling,
        response.profiling,
    ));
    Ok(())
}

async fn handle_refs(
    config: &Config,
    json_output: bool,
    symbol: String,
    context: u32,
    head: u32,
) -> Result<()> {
    let workspace_root = get_workspace_root(config)?;
    let resolved = resolve_symbol(&symbol, &workspace_root, false)
        .await
        .map_err(|e| e.into_anyhow())?;

    let result = send_request(
        "references",
        json!({
            "path": resolved.resolved.path,
            "workspace_root": workspace_root.to_string_lossy(),
            "line": resolved.resolved.line,
            "column": resolved.resolved.column.unwrap_or(0),
            "context": context,
            "head": head,
        }),
    )
    .await?;

    let refs_result: ReferencesResult = serde_json::from_value(result)?;

    if json_output {
        println!("{}", serde_json::to_string_pretty(&refs_result)?);
    } else {
        let mut cmd_parts = vec![format!("leta refs \"{}\"", symbol)];
        if context > 0 {
            cmd_parts.push(format!("-n {}", context));
        }
        let command_base = cmd_parts.join(" ");
        println!(
            "{}",
            format_references_result(&refs_result, head, &command_base)
        );
    }
    Ok(())
}

async fn handle_declaration(
    config: &Config,
    json_output: bool,
    symbol: String,
    context: u32,
    head: u32,
) -> Result<()> {
    let workspace_root = get_workspace_root(config)?;
    let resolved = resolve_symbol(&symbol, &workspace_root, false)
        .await
        .map_err(|e| e.into_anyhow())?;

    let result = send_request(
        "declaration",
        json!({
            "path": resolved.resolved.path,
            "workspace_root": workspace_root.to_string_lossy(),
            "line": resolved.resolved.line,
            "column": resolved.resolved.column.unwrap_or(0),
            "context": context,
            "head": head,
        }),
    )
    .await?;

    let decl_result: DeclarationResult = serde_json::from_value(result)?;

    if json_output {
        println!("{}", serde_json::to_string_pretty(&decl_result)?);
    } else {
        let mut cmd_parts = vec![format!("leta declaration \"{}\"", symbol)];
        if context > 0 {
            cmd_parts.push(format!("-n {}", context));
        }
        let command_base = cmd_parts.join(" ");
        println!(
            "{}",
            format_declaration_result(&decl_result, head, &command_base)
        );
    }
    Ok(())
}

async fn handle_implementations(
    config: &Config,
    json_output: bool,
    symbol: String,
    context: u32,
    head: u32,
) -> Result<()> {
    let workspace_root = get_workspace_root(config)?;
    let resolved = resolve_symbol(&symbol, &workspace_root, false)
        .await
        .map_err(|e| e.into_anyhow())?;

    let result = send_request(
        "implementations",
        json!({
            "path": resolved.resolved.path,
            "workspace_root": workspace_root.to_string_lossy(),
            "line": resolved.resolved.line,
            "column": resolved.resolved.column.unwrap_or(0),
            "context": context,
            "head": head,
        }),
    )
    .await?;

    let impl_result: ImplementationsResult = serde_json::from_value(result)?;

    if json_output {
        println!("{}", serde_json::to_string_pretty(&impl_result)?);
    } else {
        let mut cmd_parts = vec![format!("leta implementations \"{}\"", symbol)];
        if context > 0 {
            cmd_parts.push(format!("-n {}", context));
        }
        let command_base = cmd_parts.join(" ");
        println!(
            "{}",
            format_implementations_result(&impl_result, head, &command_base)
        );
    }
    Ok(())
}

async fn handle_subtypes(
    config: &Config,
    json_output: bool,
    symbol: String,
    context: u32,
    head: u32,
) -> Result<()> {
    let workspace_root = get_workspace_root(config)?;
    let resolved = resolve_symbol(&symbol, &workspace_root, false)
        .await
        .map_err(|e| e.into_anyhow())?;

    let result = send_request(
        "subtypes",
        json!({
            "path": resolved.resolved.path,
            "workspace_root": workspace_root.to_string_lossy(),
            "line": resolved.resolved.line,
            "column": resolved.resolved.column.unwrap_or(0),
            "context": context,
            "head": head,
        }),
    )
    .await?;

    let subtypes_result: SubtypesResult = serde_json::from_value(result)?;

    if json_output {
        println!("{}", serde_json::to_string_pretty(&subtypes_result)?);
    } else {
        let mut cmd_parts = vec![format!("leta subtypes \"{}\"", symbol)];
        if context > 0 {
            cmd_parts.push(format!("-n {}", context));
        }
        let command_base = cmd_parts.join(" ");
        println!(
            "{}",
            format_subtypes_result(&subtypes_result, head, &command_base)
        );
    }
    Ok(())
}

async fn handle_supertypes(
    config: &Config,
    json_output: bool,
    symbol: String,
    context: u32,
    head: u32,
) -> Result<()> {
    let workspace_root = get_workspace_root(config)?;
    let resolved = resolve_symbol(&symbol, &workspace_root, false)
        .await
        .map_err(|e| e.into_anyhow())?;

    let result = send_request(
        "supertypes",
        json!({
            "path": resolved.resolved.path,
            "workspace_root": workspace_root.to_string_lossy(),
            "line": resolved.resolved.line,
            "column": resolved.resolved.column.unwrap_or(0),
            "context": context,
            "head": head,
        }),
    )
    .await?;

    let supertypes_result: SupertypesResult = serde_json::from_value(result)?;

    if json_output {
        println!("{}", serde_json::to_string_pretty(&supertypes_result)?);
    } else {
        let mut cmd_parts = vec![format!("leta supertypes \"{}\"", symbol)];
        if context > 0 {
            cmd_parts.push(format!("-n {}", context));
        }
        let command_base = cmd_parts.join(" ");
        println!(
            "{}",
            format_supertypes_result(&supertypes_result, head, &command_base)
        );
    }
    Ok(())
}

async fn handle_calls(
    config: &Config,
    json_output: bool,
    from: Option<String>,
    to: Option<String>,
    max_depth: u32,
    include_non_workspace: bool,
    head: u32,
) -> Result<()> {
    if from.is_none() && to.is_none() {
        return Err(anyhow!("At least one of --from or --to must be specified"));
    }

    let workspace_root = get_workspace_root(config)?;

    let mut params = json!({
        "workspace_root": workspace_root.to_string_lossy(),
        "max_depth": max_depth,
        "include_non_workspace": include_non_workspace,
        "head": head,
    });

    if let (Some(from_sym), Some(to_sym)) = (&from, &to) {
        let from_resolved = resolve_symbol(from_sym, &workspace_root, false)
            .await
            .map_err(|e| e.into_anyhow())?;
        let to_resolved = resolve_symbol(to_sym, &workspace_root, false)
            .await
            .map_err(|e| e.into_anyhow())?;

        params["from_path"] = json!(from_resolved.resolved.path);
        params["from_line"] = json!(from_resolved.resolved.line);
        params["from_column"] = json!(from_resolved.resolved.column.unwrap_or(0));
        params["from_symbol"] = json!(from_sym);
        params["to_path"] = json!(to_resolved.resolved.path);
        params["to_line"] = json!(to_resolved.resolved.line);
        params["to_column"] = json!(to_resolved.resolved.column.unwrap_or(0));
        params["to_symbol"] = json!(to_sym);
        params["mode"] = json!("path");
    } else if let Some(from_sym) = &from {
        let resolved = resolve_symbol(from_sym, &workspace_root, false)
            .await
            .map_err(|e| e.into_anyhow())?;
        params["from_path"] = json!(resolved.resolved.path);
        params["from_line"] = json!(resolved.resolved.line);
        params["from_column"] = json!(resolved.resolved.column.unwrap_or(0));
        params["from_symbol"] = json!(from_sym);
        params["mode"] = json!("outgoing");
    } else if let Some(to_sym) = &to {
        let resolved = resolve_symbol(to_sym, &workspace_root, false)
            .await
            .map_err(|e| e.into_anyhow())?;
        params["to_path"] = json!(resolved.resolved.path);
        params["to_line"] = json!(resolved.resolved.line);
        params["to_column"] = json!(resolved.resolved.column.unwrap_or(0));
        params["to_symbol"] = json!(to_sym);
        params["mode"] = json!("incoming");
    }

    let result = send_request("calls", params).await?;
    let calls_result: CallsResult = serde_json::from_value(result)?;

    if json_output {
        println!("{}", serde_json::to_string_pretty(&calls_result)?);
    } else {
        let mut cmd_parts = vec!["leta calls".to_string()];
        if let Some(from_sym) = &from {
            cmd_parts.push(format!("--from \"{}\"", from_sym));
        }
        if let Some(to_sym) = &to {
            cmd_parts.push(format!("--to \"{}\"", to_sym));
        }
        cmd_parts.push(format!("--max-depth {}", max_depth));
        if include_non_workspace {
            cmd_parts.push("--include-non-workspace".to_string());
        }
        let command_base = cmd_parts.join(" ");
        println!(
            "{}",
            format_calls_result(&calls_result, head, &command_base)
        );
    }
    Ok(())
}

async fn handle_graph(
    config: &Config,
    json_output: bool,
    include_non_workspace: bool,
    include_orphans: bool,
    exclude_path: Vec<String>,
    include_path: Vec<String>,
    include_tests: bool,
    depth: Option<u32>,
) -> Result<()> {
    let workspace_root = get_workspace_root(config)?;

    let result = send_request(
        "graph",
        json!({
            "workspace_root": workspace_root.to_string_lossy(),
            "include_non_workspace": include_non_workspace,
            "exclude_patterns": exclude_path,
            "include_patterns": include_path,
            "include_tests": include_tests,
        }),
    )
    .await?;

    let graph_result: GraphResult = serde_json::from_value(result)?;
    let max_depth = depth.unwrap_or(u32::MAX);

    if json_output {
        let limited = limit_graph_depth(&graph_result, max_depth);
        println!("{}", serde_json::to_string_pretty(&limited)?);
    } else if let Some(error) = &graph_result.error {
        return Err(anyhow!("{}", error));
    } else {
        let output = format_graph_result(&graph_result, include_orphans, max_depth);
        if !output.trim().is_empty() {
            println!("{}", output);
        }
    }
    Ok(())
}

async fn handle_rename(
    config: &Config,
    json_output: bool,
    symbol: String,
    new_name: String,
    dry_run: bool,
) -> Result<()> {
    let workspace_root = get_workspace_root(config)?;
    let resolved = resolve_symbol(&symbol, &workspace_root, false)
        .await
        .map_err(|e| e.into_anyhow())?;

    let result = send_request(
        "rename",
        json!({
            "path": resolved.resolved.path,
            "workspace_root": workspace_root.to_string_lossy(),
            "line": resolved.resolved.line,
            "column": resolved.resolved.column.unwrap_or(0),
            "new_name": new_name,
            "symbol_name": resolved.resolved.name,
            "dry_run": dry_run,
        }),
    )
    .await?;

    let rename_result: RenameResult = serde_json::from_value(result)?;

    if json_output {
        println!("{}", serde_json::to_string_pretty(&rename_result)?);
    } else {
        println!("{}", format_rename_result(&rename_result));
    }
    Ok(())
}

async fn handle_replace(
    config: &Config,
    json_output: bool,
    symbol: String,
    body: Option<String>,
    file: Option<String>,
    no_check_signature: bool,
    dry_run: bool,
) -> Result<()> {
    let new_text = read_text_input(body, file)?;

    if new_text.trim().is_empty() {
        return Err(anyhow!("Replacement text is empty"));
    }

    let workspace_root = get_workspace_root(config)?;
    let resolved = resolve_symbol(&symbol, &workspace_root, false)
        .await
        .map_err(|e| e.into_anyhow())?;
    let resolved = resolved.resolved;

    let result = send_request(
        "replace",
        json!({
            "workspace_root": workspace_root.to_string_lossy(),
            "path": resolved.path,
            "line": resolved.line,
            "column": resolved.column.unwrap_or(0),
            "symbol_name": symbol,
            "symbol_kind": resolved.kind,
            "range_start_line": resolved.range_start_line,
            "range_end_line": resolved.range_end_line,
            "new_text": new_text,
            "check_signature": !no_check_signature,
            "dry_run": dry_run,
        }),
    )
    .await?;

    let replace_result: ReplaceResult = serde_json::from_value(result)?;

    if json_output {
        println!("{}", serde_json::to_string_pretty(&replace_result)?);
    } else {
        println!("{}", format_replace_result(&replace_result));
    }
    Ok(())
}

fn read_text_input(body: Option<String>, file: Option<String>) -> Result<String> {
    match (body, file) {
        (Some(text), _) => Ok(text),
        (None, Some(path)) if path == "-" => read_text_from_stdin(),
        (None, Some(path)) => {
            std::fs::read_to_string(&path).map_err(|e| anyhow!("Failed to read {}: {}", path, e))
        }
        (None, None) => read_text_from_stdin(),
    }
}

fn read_text_from_stdin() -> Result<String> {
    if std::io::stdin().is_terminal() {
        return Err(anyhow!(
            "No input provided. Use --body, --file, or pipe to stdin."
        ));
    }

    let mut text = String::new();
    std::io::stdin().read_to_string(&mut text)?;
    Ok(text)
}

fn read_create_content(body: Option<String>, file: Option<String>) -> Result<String> {
    match (body, file) {
        (Some(text), _) => Ok(text),
        (None, Some(path)) if path == "-" => read_text_from_stdin(),
        (None, Some(path)) => {
            std::fs::read_to_string(&path).map_err(|e| anyhow!("Failed to read {}: {}", path, e))
        }
        (None, None) => {
            if std::io::stdin().is_terminal() {
                Ok(String::new())
            } else {
                read_text_from_stdin()
            }
        }
    }
}

async fn handle_insert(
    config: &Config,
    json_output: bool,
    symbol: String,
    body: Option<String>,
    file: Option<String>,
    position: InsertPosition,
    dry_run: bool,
) -> Result<()> {
    let new_text = read_text_input(body, file)?;

    if new_text.trim().is_empty() {
        return Err(anyhow!("Inserted text is empty"));
    }

    let workspace_root = get_workspace_root(config)?;
    let resolved = resolve_symbol(&symbol, &workspace_root, false)
        .await
        .map_err(|e| e.into_anyhow())?;
    let resolved = resolved.resolved;

    let result = send_request(
        "insert",
        json!({
            "workspace_root": workspace_root.to_string_lossy(),
            "path": resolved.path,
            "line": resolved.line,
            "column": resolved.column.unwrap_or(0),
            "symbol_name": symbol,
            "symbol_kind": resolved.kind,
            "range_start_line": resolved.range_start_line,
            "range_end_line": resolved.range_end_line,
            "new_text": new_text,
            "position": position,
            "dry_run": dry_run,
        }),
    )
    .await?;

    let insert_result: InsertResult = serde_json::from_value(result)?;

    if json_output {
        println!("{}", serde_json::to_string_pretty(&insert_result)?);
    } else {
        println!("{}", format_insert_result(&insert_result));
    }
    Ok(())
}

fn resolve_line_edit_target(config: &Config, path: &str) -> Result<(PathBuf, PathBuf)> {
    let file_path = PathBuf::from(path)
        .canonicalize()
        .map_err(|_| anyhow!("File does not exist: {}", path))?;
    if !file_path.is_file() {
        return Err(anyhow!("Not a file: {}", file_path.display()));
    }

    let workspace_root = get_workspace_root_for_path(config, &file_path)?;
    Ok((file_path, workspace_root))
}

async fn handle_delete_lines(
    config: &Config,
    json_output: bool,
    path: String,
    start: u32,
    end: Option<u32>,
    dry_run: bool,
) -> Result<()> {
    let end_line = end.unwrap_or(start);
    let (file_path, workspace_root) = resolve_line_edit_target(config, &path)?;

    let result = send_request(
        "delete-lines",
        json!({
            "workspace_root": workspace_root.to_string_lossy(),
            "path": file_path.to_string_lossy(),
            "start_line": start,
            "end_line": end_line,
            "dry_run": dry_run,
        }),
    )
    .await?;

    let delete_result: DeleteLinesResult = serde_json::from_value(result)?;

    if json_output {
        println!("{}", serde_json::to_string_pretty(&delete_result)?);
    } else {
        println!("{}", format_delete_lines_result(&delete_result));
    }
    Ok(())
}

async fn handle_insert_at_line(
    config: &Config,
    json_output: bool,
    path: String,
    line: u32,
    body: Option<String>,
    file: Option<String>,
    dry_run: bool,
) -> Result<()> {
    let new_text = read_text_input(body, file)?;

    if new_text.trim().is_empty() {
        return Err(anyhow!("Inserted text is empty"));
    }

    let (file_path, workspace_root) = resolve_line_edit_target(config, &path)?;

    let result = send_request(
        "insert-at-line",
        json!({
            "workspace_root": workspace_root.to_string_lossy(),
            "path": file_path.to_string_lossy(),
            "line": line,
            "new_text": new_text,
            "dry_run": dry_run,
        }),
    )
    .await?;

    let insert_result: InsertAtLineResult = serde_json::from_value(result)?;

    if json_output {
        println!("{}", serde_json::to_string_pretty(&insert_result)?);
    } else {
        println!("{}", format_insert_at_line_result(&insert_result));
    }
    Ok(())
}

async fn handle_replace_lines(
    config: &Config,
    json_output: bool,
    path: String,
    lines: std::ops::RangeInclusive<u32>,
    body: Option<String>,
    file: Option<String>,
    dry_run: bool,
) -> Result<()> {
    let start = *lines.start();
    let end_line = *lines.end();
    let new_text = read_text_input(body, file)?;

    if new_text.trim().is_empty() {
        return Err(anyhow!("Replacement text is empty"));
    }

    let (file_path, workspace_root) = resolve_line_edit_target(config, &path)?;

    let result = send_request(
        "replace-lines",
        json!({
            "workspace_root": workspace_root.to_string_lossy(),
            "path": file_path.to_string_lossy(),
            "start_line": start,
            "end_line": end_line,
            "new_text": new_text,
            "dry_run": dry_run,
        }),
    )
    .await?;

    let replace_result: ReplaceLinesResult = serde_json::from_value(result)?;

    if json_output {
        println!("{}", serde_json::to_string_pretty(&replace_result)?);
    } else {
        println!("{}", format_replace_lines_result(&replace_result));
    }
    Ok(())
}

async fn handle_mv(
    config: &Config,
    json_output: bool,
    old_path: String,
    new_path: String,
    dry_run: bool,
) -> Result<()> {
    let old_path = PathBuf::from(&old_path).canonicalize()?;
    // new_path doesn't exist yet, so we resolve it relative to current dir
    let new_path = std::env::current_dir()?.join(&new_path);
    let workspace_root = get_workspace_root_for_path(config, &old_path)?;

    let result = send_request(
        "move-file",
        json!({
            "old_path": old_path.to_string_lossy(),
            "new_path": new_path.to_string_lossy(),
            "workspace_root": workspace_root.to_string_lossy(),
            "dry_run": dry_run,
        }),
    )
    .await?;

    let mv_result: MoveFileResult = serde_json::from_value(result)?;

    if json_output {
        println!("{}", serde_json::to_string_pretty(&mv_result)?);
    } else {
        println!("{}", format_move_file_result(&mv_result));
    }
    Ok(())
}

async fn handle_create_file(
    config: &Config,
    json_output: bool,
    path: String,
    body: Option<String>,
    file: Option<String>,
    force: bool,
    dry_run: bool,
) -> Result<()> {
    let content = read_create_content(body, file)?;
    let file_path = std::env::current_dir()?.join(&path);
    let workspace_root = get_workspace_root_for_path(config, &file_path)?;

    let result = send_request(
        "create-file",
        json!({
            "workspace_root": workspace_root.to_string_lossy(),
            "path": file_path.to_string_lossy(),
            "content": content,
            "overwrite": force,
            "dry_run": dry_run,
        }),
    )
    .await?;

    let create_result: CreateFileResult = serde_json::from_value(result)?;

    if json_output {
        println!("{}", serde_json::to_string_pretty(&create_result)?);
    } else {
        println!("{}", format_create_file_result(&create_result));
    }
    Ok(())
}

async fn handle_delete_file(
    config: &Config,
    json_output: bool,
    path: String,
    force: bool,
    dry_run: bool,
) -> Result<()> {
    let file_path = std::env::current_dir()?.join(&path);
    let workspace_root = get_workspace_root_for_path(config, &file_path)?;

    let result = send_request(
        "delete-file",
        json!({
            "workspace_root": workspace_root.to_string_lossy(),
            "path": file_path.to_string_lossy(),
            "force": force,
            "dry_run": dry_run,
        }),
    )
    .await?;

    let delete_result: DeleteFileResult = serde_json::from_value(result)?;

    if json_output {
        println!("{}", serde_json::to_string_pretty(&delete_result)?);
    } else {
        println!("{}", format_delete_file_result(&delete_result));
    }
    Ok(())
}

async fn handle_delete_dir(
    config: &Config,
    json_output: bool,
    path: String,
    recursive: bool,
    force: bool,
    dry_run: bool,
) -> Result<()> {
    let dir_path = std::env::current_dir()?.join(&path);
    ensure_not_cwd_or_ancestor(Path::new(&path))?;
    let workspace_root = get_workspace_root_for_path(config, &dir_path)?;

    let result = send_request(
        "delete-dir",
        json!({
            "workspace_root": workspace_root.to_string_lossy(),
            "path": dir_path.to_string_lossy(),
            "recursive": recursive,
            "force": force,
            "dry_run": dry_run,
        }),
    )
    .await?;

    let delete_result: DeleteDirResult = serde_json::from_value(result)?;

    if json_output {
        println!("{}", serde_json::to_string_pretty(&delete_result)?);
    } else {
        println!("{}", format_delete_dir_result(&delete_result));
    }
    Ok(())
}

/// Refuse to delete the current directory or any of its ancestors.
///
/// Missing paths are skipped: there is nothing to delete, and `--force`
/// should still succeed.
fn ensure_not_cwd_or_ancestor(path: &Path) -> Result<()> {
    if let Ok(target) = path.canonicalize() {
        let cwd = std::env::current_dir()?.canonicalize()?;
        if cwd.starts_with(&target) {
            return Err(anyhow!(
                "Refusing to delete the current directory or an ancestor: {}",
                path.display()
            ));
        }
    }
    Ok(())
}
