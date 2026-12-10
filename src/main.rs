mod action;
mod actions;
mod agent_cli;
mod app;
mod config;
mod diagnose;
mod event;
mod export;
mod format;
mod mcp;
#[cfg(feature = "perf-tracing")]
mod perf;
mod system;
mod treemap;
mod ui;
mod wait;

use std::io::stdout;
use std::path::PathBuf;
use std::time::Duration;

use app::App;
use clap::Parser;
use color_eyre::Result;
use color_eyre::eyre::eyre;
use config::{load_config, load_config_from_path};
use crossterm::event::{DisableMouseCapture, EnableMouseCapture, MouseEventKind};
use crossterm::execute;
use event::{Event, EventHandler};

#[derive(Parser)]
#[command(
    name = "treetop",
    version,
    about = "TUI system monitor with treemap visualization",
    after_help = "Run without arguments for the interactive treemap. Use --json, `treetop mcp` \
or `treetop schema` for scripts and AI agents."
)]
struct Cli {
    #[command(subcommand)]
    command: Option<Command>,

    /// Path to config file
    #[arg(long, global = true)]
    config: Option<PathBuf>,

    /// Refresh rate in milliseconds
    #[arg(long)]
    refresh_rate: Option<u64>,

    /// Color mode: name, memory, cpu, user, group, mono
    #[arg(long)]
    color_mode: Option<String>,

    /// Color support: auto, 256, truecolor, mono
    #[arg(long)]
    color: Option<String>,

    /// Print one snapshot as JSON to stdout and exit (for scripts and agents).
    #[arg(long, default_value_t = false)]
    json: bool,

    /// With --json: keep only the first N processes after sorting.
    #[arg(long, value_name = "N", requires = "json")]
    top: Option<usize>,

    /// With --json: only processes whose name or command contains TEXT
    /// (case-insensitive).
    #[arg(long, value_name = "TEXT", requires = "json")]
    filter: Option<String>,

    /// With --json: sort by memory (default), cpu, name, io (disk rate) or
    /// gpu (dedicated GPU memory).
    #[arg(
        long,
        value_name = "KEY",
        requires = "json",
        default_value = "memory",
        value_parser = ["memory", "mem", "cpu", "name", "io", "gpu"]
    )]
    sort: String,

    /// With --json: also emit rolled-up groups: `app` (apps with their
    /// helpers; coding agents with everything they spawned), `user` or
    /// `container` (Linux).
    #[arg(long, value_name = "BY", requires = "json", value_parser = ["app", "user", "container"])]
    group_by: Option<String>,

    /// With --json: omit command lines, which can contain secrets.
    #[arg(long, default_value_t = false, requires = "json")]
    no_cmd: bool,

    /// With --json: CPU sampling window in milliseconds. CPU usage needs two
    /// samples, so this is how long the snapshot takes.
    #[arg(long, value_name = "MS", requires = "json", default_value_t = 500)]
    sample_ms: u64,

    /// With --json: keep sampling and print one compact JSON snapshot per
    /// line (NDJSON) until interrupted or --count is reached.
    #[arg(long, default_value_t = false, requires = "json")]
    watch: bool,

    /// With --watch: milliseconds between snapshots.
    #[arg(long, value_name = "MS", requires = "watch", default_value_t = 2000)]
    interval_ms: u64,

    /// With --watch: stop after N snapshots.
    #[arg(long, value_name = "N", requires = "watch")]
    count: Option<u64>,

    /// Run headless performance capture without interactive terminal.
    #[arg(long, default_value_t = false)]
    perf_capture: bool,

    /// Number of capture iterations for perf mode.
    #[arg(long, default_value_t = 120)]
    perf_iterations: usize,

    /// Headless terminal width for perf mode.
    #[arg(long, default_value_t = 160)]
    perf_width: u16,

    /// Headless terminal height for perf mode.
    #[arg(long, default_value_t = 50)]
    perf_height: u16,

    /// Perf tracing output file (JSON lines).
    #[arg(long, default_value = "target/perf/perf_spans.jsonl")]
    perf_output: PathBuf,
}

#[derive(clap::Subcommand)]
enum Command {
    /// Print the JSON Schema of the --json document and exit.
    Schema,
    /// Run a Model Context Protocol server over stdio.
    Mcp,
    /// Plan (dry run, the default) or execute a terminate/kill.
    ///
    /// Without --confirm this only prints what would happen and a
    /// confirmation token. Execution needs `allow_actions = true` under
    /// [agent] in the config. Protected processes are never touched.
    Kill {
        /// Process to act on.
        pid: u32,
        /// term (ask to exit) or kill (force).
        #[arg(long, default_value = "term", value_parser = ["term", "kill"])]
        signal: String,
        /// Include all descendants (children are signalled first).
        #[arg(long)]
        tree: bool,
        /// Execute, using the token printed by the dry run.
        #[arg(long, value_name = "TOKEN")]
        confirm: Option<String>,
        /// Execute without a token (only when require_confirmation = false).
        #[arg(long, conflicts_with = "confirm")]
        yes: bool,
        /// Machine-readable output.
        #[arg(long)]
        json: bool,
    },
    /// Plan, or with --confirm execute, a niceness change through the same
    /// safe pipeline as `kill` (dry run, token, policy, audit).
    ///
    /// Needs "renice" in [agent] allowed_signals. Lowering niceness (raising
    /// priority) also needs `allow_priority_raise = true`.
    Renice {
        /// Process to act on.
        pid: u32,
        /// New niceness, -20 (highest priority) to 19 (lowest).
        #[arg(long, allow_hyphen_values = true, value_parser = clap::value_parser!(i8).range(-20..=19))]
        nice: i8,
        /// Include all descendants.
        #[arg(long)]
        tree: bool,
        /// Execute, using the token printed by the dry run.
        #[arg(long, value_name = "TOKEN")]
        confirm: Option<String>,
        /// Execute without a token (only when require_confirmation = false).
        #[arg(long, conflicts_with = "confirm")]
        yes: bool,
        /// Machine-readable output.
        #[arg(long)]
        json: bool,
    },
    /// Sample the system and report findings (memory pressure, runaway CPU,
    /// leaks, zombies, heavy agents) with suggested next steps.
    Diagnose {
        /// Total sampling time in milliseconds.
        #[arg(long, value_name = "MS", default_value_t = 3000)]
        duration_ms: u64,
        /// Number of samples (at least 2).
        #[arg(long, default_value_t = 3)]
        samples: usize,
        /// Exit 1 when the worst finding is at least this severe.
        #[arg(long, value_name = "LEVEL", value_parser = ["info", "warning", "critical"])]
        fail_on: Option<String>,
        /// Machine-readable output.
        #[arg(long)]
        json: bool,
    },
    /// Block until every condition holds (exit 0) or the timeout passes
    /// (exit 124). Conditions: mem<70%, swap<50%, cpu<20%, gone:PID,
    /// running:NAME, pid-mem:PID<500MB, pid-cpu:PID<5%.
    Wait {
        /// Condition to wait for; repeat to require several.
        #[arg(long, value_name = "COND", required = true)]
        until: Vec<String>,
        /// Give up after this many milliseconds (0 = never).
        #[arg(long, value_name = "MS", default_value_t = 60000)]
        timeout_ms: u64,
        /// Milliseconds between checks.
        #[arg(long, value_name = "MS", default_value_t = 1000)]
        interval_ms: u64,
        /// Machine-readable output.
        #[arg(long)]
        json: bool,
    },
    /// List listening TCP/UDP sockets with their processes ("what is on
    /// :3000?"). Exits 1 if --port is given and nothing listens on it.
    Ports {
        /// Only this port.
        #[arg(long, value_name = "PORT", value_parser = clap::value_parser!(u16).range(1..))]
        port: Option<u16>,
        /// Machine-readable output.
        #[arg(long)]
        json: bool,
    },
    /// Resource use of each coding agent and everything it spawned:
    /// processes, memory now and at peak, CPU time, ports.
    Agents {
        /// Machine-readable output.
        #[arg(long)]
        json: bool,
    },
    /// Show the audit log of planned and executed actions.
    Actions {
        /// Number of most recent entries.
        #[arg(long, default_value_t = 20)]
        limit: usize,
        /// Machine-readable output.
        #[arg(long)]
        json: bool,
    },
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<()> {
    color_eyre::install()?;

    let cli = Cli::parse();

    match cli.command {
        Some(Command::Schema) => {
            println!("{}", serde_json::to_string_pretty(&export::json_schema())?);
            return Ok(());
        }
        Some(Command::Mcp) => return mcp::run_stdio(load_config_for_cli(&cli)),
        _ => {}
    }

    let config = load_config_for_cli(&cli);

    let code = match &cli.command {
        Some(Command::Kill {
            pid,
            signal,
            tree,
            confirm,
            yes,
            json,
        }) => Some(agent_cli::run_action(
            &config,
            agent_cli::ActionArgs {
                pid: *pid,
                action: actions::ActionKind::parse(signal).expect("clap validates --signal"),
                tree: *tree,
                confirm: confirm.clone(),
                yes: *yes,
                json: *json,
            },
        )?),
        Some(Command::Renice {
            pid,
            nice,
            tree,
            confirm,
            yes,
            json,
        }) => Some(agent_cli::run_action(
            &config,
            agent_cli::ActionArgs {
                pid: *pid,
                action: actions::ActionKind::Renice(*nice),
                tree: *tree,
                confirm: confirm.clone(),
                yes: *yes,
                json: *json,
            },
        )?),
        Some(Command::Diagnose {
            duration_ms,
            samples,
            fail_on,
            json,
        }) => Some(agent_cli::diagnose(
            *duration_ms,
            *samples,
            fail_on.as_deref(),
            *json,
        )?),
        Some(Command::Wait {
            until,
            timeout_ms,
            interval_ms,
            json,
        }) => Some(agent_cli::wait(
            &config,
            until,
            *timeout_ms,
            *interval_ms,
            *json,
        )?),
        Some(Command::Ports { port, json }) => Some(agent_cli::ports(*port, *json)?),
        Some(Command::Agents { json }) => Some(agent_cli::agents(*json)?),
        Some(Command::Actions { limit, json }) => {
            Some(agent_cli::list_actions(&config, *limit, *json)?)
        }
        _ => None,
    };
    if let Some(code) = code {
        std::process::exit(code);
    }

    if cli.perf_capture {
        return run_perf_capture(config, &cli);
    }

    if cli.json {
        return run_json_snapshot(&cli);
    }

    let mut terminal = ratatui::init();
    execute!(stdout(), EnableMouseCapture)?;

    let original_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |panic_info| {
        let _ = execute!(std::io::stdout(), DisableMouseCapture);
        ratatui::restore();
        original_hook(panic_info);
    }));

    let result = run(&mut terminal, config).await;

    execute!(stdout(), DisableMouseCapture)?;
    ratatui::restore();

    result
}

async fn run(terminal: &mut ratatui::DefaultTerminal, config: config::Config) -> Result<()> {
    let tick_rate = Duration::from_millis(config.general.refresh_rate_ms);
    let mut app = App::new(config);
    let mut events = EventHandler::new(tick_rate);

    terminal.draw(|frame| ui::draw(frame, &mut app))?;

    while app.running {
        if let Some(event) = events.next().await {
            let mut should_draw = false;
            match event {
                Event::Key(key) => {
                    if key.kind == crossterm::event::KeyEventKind::Press {
                        let action = app.map_key(key);
                        app.dispatch(action);
                        should_draw = true;
                    }
                }
                Event::Mouse(mouse) => {
                    if mouse.kind == MouseEventKind::Down(crossterm::event::MouseButton::Left) {
                        let action = action::Action::SelectAt(mouse.column, mouse.row);
                        app.dispatch(action);
                        should_draw = true;
                    }
                }
                Event::Tick => {
                    app.refresh_data();
                    should_draw = true;
                }
                Event::Animate => {
                    if app.is_animating() {
                        app.tick_animation();
                        should_draw = true;
                    }
                }
                Event::Resize => {
                    app.on_resize();
                    should_draw = true;
                }
            }
            if should_draw {
                terminal.draw(|frame| ui::draw(frame, &mut app))?;
            }
        }
    }

    Ok(())
}

fn load_config_for_cli(cli: &Cli) -> config::Config {
    let mut config = match &cli.config {
        Some(path) => load_config_from_path(path),
        None => load_config(),
    };

    if let Some(rate) = cli.refresh_rate {
        config.general.refresh_rate_ms = rate;
    }
    if let Some(ref mode) = cli.color_mode {
        config.general.default_color_mode = mode.clone();
    }
    if let Some(ref support) = cli.color {
        config.general.color_support = support.clone();
    }

    config
}

fn run_json_snapshot(cli: &Cli) -> Result<()> {
    use std::io::Write;

    let sort = export::ExportSort::parse(&cli.sort)
        .ok_or_else(|| eyre!("--sort must be one of: memory, cpu, name"))?;
    let opts = export::ExportOptions {
        top: cli.top,
        filter: cli.filter.clone(),
        sort,
        omit_command: cli.no_cmd,
        group_by: cli
            .group_by
            .as_deref()
            .and_then(system::grouping::GroupBy::parse),
    };

    // CPU percentages are deltas between two refreshes; sysinfo needs a
    // minimum gap between them to report anything meaningful.
    let mut collector = system::collector::Collector::new();
    let first_wait = Duration::from_millis(cli.sample_ms).max(sysinfo::MINIMUM_CPU_UPDATE_INTERVAL);
    std::thread::sleep(first_wait);

    let mut out = std::io::stdout().lock();

    if !cli.watch {
        let doc = export::JsonSnapshot::from_snapshot(&collector.refresh(), &opts);
        let written = serde_json::to_writer_pretty(&mut out, &doc)
            .map_err(std::io::Error::from)
            .and_then(|_| writeln!(out));
        return match written {
            // A reader that stops early (`| head`) is a normal way to stop.
            Err(e) if e.kind() == std::io::ErrorKind::BrokenPipe => Ok(()),
            other => Ok(other?),
        };
    }

    let interval = Duration::from_millis(cli.interval_ms).max(sysinfo::MINIMUM_CPU_UPDATE_INTERVAL);
    let mut emitted: u64 = 0;
    loop {
        let doc = export::JsonSnapshot::from_snapshot(&collector.refresh(), &opts);
        let line = serde_json::to_string(&doc)?;
        // A closed pipe (e.g. `| head -n 3`) is a normal way to stop.
        if writeln!(out, "{line}").and_then(|_| out.flush()).is_err() {
            return Ok(());
        }
        emitted += 1;
        if cli.count.is_some_and(|n| emitted >= n) {
            return Ok(());
        }
        std::thread::sleep(interval);
    }
}

fn run_perf_capture(config: config::Config, cli: &Cli) -> Result<()> {
    #[cfg(not(feature = "perf-tracing"))]
    {
        let _ = (config, cli);
        Err(eyre!(
            "--perf-capture requires the `perf-tracing` feature; run with `cargo run --features perf-tracing -- --perf-capture`"
        ))
    }

    #[cfg(feature = "perf-tracing")]
    {
        if cli.perf_iterations == 0 {
            return Err(eyre!("--perf-iterations must be greater than 0"));
        }
        if cli.perf_width == 0 || cli.perf_height == 0 {
            return Err(eyre!(
                "--perf-width and --perf-height must be greater than 0"
            ));
        }

        if cli.perf_output.exists() {
            std::fs::remove_file(&cli.perf_output)?;
        }
        perf::init_tracing_json(&cli.perf_output)?;

        let mut app = App::new(config);
        let backend = ratatui::backend::TestBackend::new(cli.perf_width, cli.perf_height);
        let mut terminal = ratatui::Terminal::new(backend)?;
        let mut process_counts = Vec::with_capacity(cli.perf_iterations);

        for _ in 0..cli.perf_iterations {
            app.refresh_data();
            process_counts.push(app.snapshot.process_tree.processes.len());
            terminal.draw(|frame| ui::draw(frame, &mut app))?;
        }

        perf::write_baseline_artifacts(
            &cli.perf_output,
            cli.perf_iterations,
            cli.perf_width,
            cli.perf_height,
            &process_counts,
        )?;

        println!("Perf baseline updated:");
        println!(" - docs/perf_baseline.json");
        println!(" - docs/PERF_BASELINE.md");
        println!(" - {}", cli.perf_output.display());
        Ok(())
    }
}
