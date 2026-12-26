use std::io::IsTerminal;
use std::path::PathBuf;

use anyhow::Result;
use clap::{Args as ClapArgs, Parser, Subcommand};

use spacegrove::scan::{Method, Options};
use spacegrove::view::{DupBy, Sort, Units};

mod cli;
#[cfg(feature = "gui")]
mod gui;
mod session;
mod tui;
#[cfg(feature = "web")]
mod web;

#[derive(Parser)]
#[command(
    name = "spacegrove",
    version,
    about = "Very fast disk space analyzer for Linux, Windows and macOS",
    long_about = "Very fast disk space analyzer for Linux, Windows and macOS.\n\n\
        Without a subcommand it opens the terminal interface (or prints a summary when the \
        output is not a terminal). A path can be a folder, a drive, an NTFS or ext4 partition or \
        image, a saved MFT, or a CSV exported by SpaceGrove or WizTree.\n\n\
        Run it as administrator (or root) to read the file table of whole drives directly, which \
        is much faster than listing folders.",
    args_conflicts_with_subcommands = true
)]
struct Args {
    /// Folders or drives to scan. The current folder when there is none.
    paths: Vec<PathBuf>,

    #[command(flatten)]
    scan: ScanArgs,

    #[command(subcommand)]
    cmd: Option<Cmd>,
}

#[derive(ClapArgs, Clone)]
pub struct ScanArgs {
    /// How to read the disk.
    #[arg(long, value_enum, default_value_t = Method::Auto, global = true)]
    method: Method,
    /// Threads for listing folders; 0 chooses.
    #[arg(long, default_value_t = 0, global = true)]
    threads: usize,
    /// Enter other file systems mounted inside the folder.
    #[arg(short = 'X', long, global = true)]
    cross_mounts: bool,
    /// Leave out names, or full paths, with * and ?. Can be repeated.
    #[arg(short = 'x', long, value_name = "PATTERN", global = true)]
    exclude: Vec<String>,
    /// Units for sizes.
    #[arg(short, long, value_enum, default_value_t = Units::Binary, global = true)]
    units: Units,
}

impl ScanArgs {
    fn options(&self) -> Options {
        Options {
            method: self.method,
            threads: self.threads,
            cross_mounts: self.cross_mounts,
            exclude: self.exclude.clone(),
        }
    }
}

#[derive(Subcommand)]
enum Cmd {
    /// The largest folders and files, as a tree.
    Tree {
        paths: Vec<PathBuf>,
        /// Levels to show.
        #[arg(short, long, default_value_t = 2)]
        depth: usize,
        /// Items per folder.
        #[arg(short = 'n', long, default_value_t = 12)]
        count: usize,
        #[arg(long)]
        json: bool,
    },
    /// The largest files.
    Top {
        paths: Vec<PathBuf>,
        #[arg(short = 'n', long, default_value_t = 30)]
        count: usize,
        /// Only what matches this search (see `find`).
        #[arg(short, long, default_value = "")]
        filter: String,
        #[arg(long)]
        json: bool,
    },
    /// Space by file extension.
    Types {
        paths: Vec<PathBuf>,
        #[arg(short = 'n', long, default_value_t = 30)]
        count: usize,
        #[arg(long)]
        json: bool,
    },
    /// Repeated files and the space they waste.
    Dups {
        paths: Vec<PathBuf>,
        /// What makes two files equal. `content` reads the candidates; the others do not.
        #[arg(long, value_enum, default_value_t = DupBy::Content)]
        by: DupBy,
        /// Ignore smaller files (`500k`, `10m`...).
        #[arg(long, default_value = "1m")]
        min_size: String,
        #[arg(short = 'n', long, default_value_t = 30)]
        count: usize,
        #[arg(long)]
        json: bool,
    },
    /// Search files and folders.
    ///
    /// Terms: `*.mp3|*.wav`, `!*.log`, `>=500m`, `a>1g` (allocated), `<2020/01/01`, `>=today-7`,
    /// `>now-2h`, `=folder`, `=file`, `=link`, `=hardlink`, `"two words"`, `node_modules/`
    /// (path), `namelen>100`, `pathlen>260`, `re:regex`.
    Find {
        query: String,
        paths: Vec<PathBuf>,
        #[arg(long, value_enum, default_value_t = Sort::Allocated)]
        sort: Sort,
        /// 0 shows everything.
        #[arg(short = 'n', long, default_value_t = 0)]
        count: usize,
        /// Only the paths, for other programs.
        #[arg(long)]
        paths_only: bool,
        /// With --paths-only, end each path with a NUL byte (for `xargs -0`).
        #[arg(short = '0', long, requires = "paths_only")]
        null: bool,
    },
    /// Write the file list as CSV (or TSV, by the extension), compatible with WizTree.
    Export(cli::ExportArgs),
    /// Draw the treemap to a PNG file.
    Treemap {
        paths: Vec<PathBuf>,
        #[arg(short, long)]
        out: PathBuf,
        #[arg(long, default_value_t = 1920)]
        width: u32,
        #[arg(long, default_value_t = 1080)]
        height: u32,
        /// Areas by logical size instead of allocated size.
        #[arg(long)]
        logical: bool,
        #[arg(long)]
        gray: bool,
        /// Show the free space of the drive too.
        #[arg(long)]
        free: bool,
    },
    /// Drives and mounted file systems.
    Drives {
        #[arg(long)]
        json: bool,
    },
    /// Save the Master File Table of an NTFS drive; the file can be scanned later, anywhere.
    DumpMft { drive: PathBuf, out: PathBuf },
    /// Terminal interface.
    Tui { paths: Vec<PathBuf> },
    /// Desktop window.
    #[cfg(feature = "gui")]
    Gui { paths: Vec<PathBuf> },
    /// Web interface and JSON API, for headless servers.
    #[cfg(feature = "web")]
    Web(web::WebArgs),
}

/// Started by double click: the console exists only for this program.
#[cfg(all(windows, feature = "gui"))]
fn own_console() -> bool {
    let mut ids = [0u32; 2];
    unsafe { windows_sys::Win32::System::Console::GetConsoleProcessList(ids.as_mut_ptr(), 2) == 1 }
}

fn main() {
    let code = match run() {
        Ok(()) => 0,
        // `spacegrove top | head` is not an error.
        Err(e)
            if e.downcast_ref::<std::io::Error>()
                .is_some_and(|e| e.kind() == std::io::ErrorKind::BrokenPipe) =>
        {
            0
        }
        Err(e) => {
            eprintln!("spacegrove: {e:#}");
            1
        }
    };
    std::process::exit(code);
}

fn run() -> Result<()> {
    let args = Args::parse();
    let (scan, units) = (args.scan.options(), args.scan.units);
    let c = cli::Ctx { scan, units };
    match args.cmd {
        None => {
            #[cfg(all(windows, feature = "gui"))]
            if args.paths.is_empty() && own_console() {
                unsafe { windows_sys::Win32::System::Console::FreeConsole() };
                return gui::run(c.scan, c.units, Vec::new());
            }
            if std::io::stdout().is_terminal() && std::io::stdin().is_terminal() {
                tui::run(c.scan, c.units, args.paths)
            } else {
                cli::tree(&c, args.paths, 2, 12, false)
            }
        }
        Some(Cmd::Tree {
            paths,
            depth,
            count,
            json,
        }) => cli::tree(&c, paths, depth, count, json),
        Some(Cmd::Top {
            paths,
            count,
            filter,
            json,
        }) => cli::top(&c, paths, count, &filter, json),
        Some(Cmd::Types { paths, count, json }) => cli::types(&c, paths, count, json),
        Some(Cmd::Dups {
            paths,
            by,
            min_size,
            count,
            json,
        }) => cli::dups(&c, paths, by, &min_size, count, json),
        Some(Cmd::Find {
            query,
            paths,
            sort,
            count,
            paths_only,
            null,
        }) => cli::find(&c, paths, &query, sort, count, paths_only, null),
        Some(Cmd::Export(a)) => cli::export(&c, a),
        Some(Cmd::Treemap {
            paths,
            out,
            width,
            height,
            logical,
            gray,
            free,
        }) => cli::treemap(&c, paths, &out, (width, height), logical, gray, free),
        Some(Cmd::Drives { json }) => cli::drives(&c, json),
        Some(Cmd::DumpMft { drive, out }) => cli::dump_mft(&drive, &out),
        Some(Cmd::Tui { paths }) => tui::run(c.scan, c.units, paths),
        #[cfg(feature = "gui")]
        Some(Cmd::Gui { paths }) => gui::run(c.scan, c.units, paths),
        #[cfg(feature = "web")]
        Some(Cmd::Web(a)) => web::run(c.scan, c.units, a),
    }
}
