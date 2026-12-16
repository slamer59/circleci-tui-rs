//! CircleCI TUI - Main Entry Point
//!
//! A terminal user interface for interacting with CircleCI pipelines, workflows, and jobs.
//! This application provides a fast, keyboard-driven interface for monitoring CI/CD pipelines.

use anyhow::{anyhow, Result};
use crossterm::{
    cursor,
    event::{DisableMouseCapture, EnableMouseCapture},
    execute,
    terminal::{disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen},
};
use ratatui::{backend::CrosstermBackend, Terminal};
use std::io;

mod api;
mod app;
mod cache;
mod config;
mod events;
mod git;
mod models;
mod preferences;
mod theme;
mod ui;

use app::App;
use config::Config;
use crossterm::event::{self, Event, KeyEventKind};
use ratatui::backend::Backend;
use std::time::Duration;

/// Run the application with async support for log streaming
async fn run_app<B: Backend>(app: &mut App, terminal: &mut Terminal<B>) -> Result<()>
where
    B::Error: std::error::Error + Send + Sync + 'static,
{
    loop {
        // Process completed background tasks (non-blocking)
        app.process_bg_results();

        // Draw the UI
        terminal.draw(|f| app.render(f))?;

        // Check if we need to load logs (initial load for newly opened modal)
        if let Some(job_number) = app.pending_log_load.take() {
            app.spawn_log_load(job_number);
        }

        // Check if we need to refresh logs for streaming jobs
        if let Some(job_number) = app.should_refresh_logs() {
            // Mark refresh started to prevent duplicate spawns
            if let Some(modal) = &mut app.log_modal {
                modal.mark_refresh_started();
            }
            app.spawn_log_load(job_number);
        }

        // Check if we need to load workflows
        if let Some(pipeline_id) = app.pending_workflow_load.take() {
            app.spawn_workflow_load(pipeline_id);
        }

        // Check if we need to load jobs
        if let Some(workflow_id) = app.pending_job_load.take() {
            app.spawn_job_load(workflow_id);
        }

        // Check if we need to load more jobs (pagination)
        if let Some(workflow_id) = app.pending_load_more_jobs.take() {
            // Get page token before spawning
            let page_token = app
                .pipeline_detail_screen
                .as_ref()
                .and_then(|d| d.next_page_token.clone());
            if let Some(token) = page_token {
                app.spawn_more_jobs_load(workflow_id, token);
            }
        }

        // Check if pipeline detail screen needs to fetch logs for powerline
        if let Some(job_number) = app
            .pipeline_detail_screen
            .as_ref()
            .and_then(|detail| detail.pending_log_fetch)
        {
            app.spawn_powerline_log_load(job_number);
        }

        // Tick powerline to handle notification expiry
        app.tick_powerline();

        // Process prefetch results (non-blocking)
        app.process_prefetch_results();

        // Trigger prefetch for visible jobs (viewport-based)
        let terminal_height = terminal.size()?.height;
        app.trigger_prefetch(terminal_height);

        // Handle input events with a timeout (50ms for smooth animations)
        if event::poll(Duration::from_millis(50))? {
            if let Event::Key(key) = event::read()? {
                // Only process key press events, not key release
                if key.kind == KeyEventKind::Press {
                    app.handle_event(key)?;
                }
            }
        }

        // Check if we should quit
        if app.should_quit {
            break;
        }
    }

    Ok(())
}

fn sanitize_name(s: &str) -> String {
    s.chars()
        .map(|c| if c.is_alphanumeric() || c == '-' || c == '_' { c } else { '-' })
        .collect::<String>()
        .trim_matches('-')
        .to_string()
}

struct CliOptions {
    export_mode: bool,
    demo: bool,
    all_jobs: bool,
    all_steps: bool,
    branch: Option<String>,
}

fn parse_cli_options(args: &[String]) -> Result<CliOptions> {
    let mut options = CliOptions {
        export_mode: false,
        demo: false,
        all_jobs: false,
        all_steps: false,
        branch: None,
    };
    let mut args = args.iter().skip(1);

    while let Some(arg) = args.next() {
        match arg.as_str() {
            "-e" | "--export" => options.export_mode = true,
            "-d" | "--demo" => options.demo = true,
            "--all-jobs" => options.all_jobs = true,
            "--all-steps" => options.all_steps = true,
            "-b" | "--branch" => {
                let branch = args
                    .next()
                    .ok_or_else(|| anyhow!("{} requires a branch name", arg))?;
                if branch.starts_with('-') {
                    return Err(anyhow!("{} requires a branch name", arg));
                }
                options.branch = Some(branch.clone());
            }
            _ => {
                if let Some(branch) = arg.strip_prefix("--branch=") {
                    if branch.is_empty() {
                        return Err(anyhow!("--branch requires a branch name"));
                    }
                    options.branch = Some(branch.to_string());
                }
            }
        }
    }

    if options.branch.is_some() && !options.export_mode {
        return Err(anyhow!("-b/--branch can only be used with -e/--export"));
    }
    if options.all_jobs && !options.export_mode {
        return Err(anyhow!("--all-jobs can only be used with -e/--export"));
    }

    Ok(options)
}

async fn run_export(config: Config, options: CliOptions) -> Result<()> {
    use api::client::CircleCIClient;
    use indicatif::{MultiProgress, ProgressBar, ProgressStyle};
    use std::sync::Arc;

    let all_jobs = options.all_jobs;
    let all_steps = options.all_steps;
    let branch = match options.branch {
        Some(branch) => branch,
        None => git::get_current_branch()
            .ok_or_else(|| anyhow!("Not on a git branch or not in a git repository"))?,
    };

    eprintln!("Fetching logs for branch: {}", branch);

    let api = Arc::new(
        CircleCIClient::new(config.circle_token, config.project_slug)
            .map_err(|e| anyhow!("Failed to create API client: {}", e))?,
    );

    let pipelines = api
        .get_pipelines_filtered(1, Some(&branch), false)
        .await
        .map_err(|e| anyhow!("Failed to fetch pipelines: {}", e))?;

    let pipeline = pipelines
        .into_iter()
        .next()
        .ok_or_else(|| anyhow!("No pipelines found for branch '{}'", branch))?;

    eprintln!(
        "Pipeline #{} - {}",
        pipeline.number,
        pipeline.vcs.commit_subject
    );

    let mut export_jobs = Vec::new();
    let mut workflow_page = None;
    loop {
        let (workflows, next_page) = api
            .get_workflows_page(&pipeline.id, workflow_page.as_deref())
            .await
            .map_err(|e| anyhow!("Failed to fetch workflows: {}", e))?;

        for workflow in workflows {
            let mut job_page = None;
            loop {
                let (jobs, next_page) = api
                    .get_jobs_page(&workflow.id, job_page.as_deref())
                    .await
                    .map_err(|e| anyhow!("Failed to fetch jobs for {}: {}", workflow.name, e))?;

                export_jobs.extend(
                    jobs.into_iter()
                        .filter(|job| all_jobs || matches!(job.status.as_str(), "failed" | "error"))
                        .map(|job| (workflow.name.clone(), job)),
                );

                if next_page.is_none() {
                    break;
                }
                job_page = next_page;
            }
        }

        if next_page.is_none() {
            break;
        }
        workflow_page = next_page;
    }

    let job_label = if all_jobs { "job" } else { "failed job" };
    if export_jobs.is_empty() {
        eprintln!("No {}s found.", job_label);
        return Ok(());
    }

    // Export dir: ci-logs/{pipeline_number}/
    let git_root = git2::Repository::discover(".")
        .ok()
        .and_then(|r| r.workdir().map(|p| p.to_path_buf()))
        .unwrap_or_else(|| std::env::current_dir().unwrap());
    let today = chrono::Local::now().format("%Y-%m-%d").to_string();
    let export_dir = git_root
        .join("ci-logs")
        .join(&today)
        .join(pipeline.number.to_string());
    std::fs::create_dir_all(&export_dir)
        .map_err(|e| anyhow!("Failed to create export directory: {}", e))?;
    let export_dir = std::fs::canonicalize(&export_dir)
        .map_err(|e| anyhow!("Failed to resolve export directory path: {}", e))?;

    let mp = Arc::new(MultiProgress::new());
    let bar_style = ProgressStyle::with_template(
        "{spinner:.red} {prefix:.bold} [{bar:30.cyan/blue}] {pos}/{len} steps - {msg}",
    )
    .unwrap()
    .tick_chars("⠋⠙⠹⠸⠼⠴⠦⠧⠇⠏ ");

    let done_style = ProgressStyle::with_template("  {prefix:.bold.green} - {msg}").unwrap();

    // Each task returns (job_filename, per-step filenames) on success
    let handles: Vec<_> = export_jobs
        .into_iter()
        .map(|(workflow_name, job)| {
            let api = Arc::clone(&api);
            let mp = Arc::clone(&mp);
            let bar_style = bar_style.clone();
            let done_style = done_style.clone();
            let job_base = format!(
                "{}-{}",
                sanitize_name(&workflow_name),
                sanitize_name(&job.name)
            );
            let job_number = job.job_number;
            let job_base = if all_jobs {
                format!("{}-{}", job_base, job_number)
            } else {
                job_base
            };
            let filename = format!("{}.log", job_base);
            let log_path = export_dir.join(&filename);
            let export_dir = export_dir.clone();
            let prefix = format!("{}/{}", workflow_name, job.name);

            tokio::spawn(async move {
                let pb = mp.add(ProgressBar::new(0));
                pb.set_style(bar_style);
                pb.set_prefix(prefix);
                pb.set_message("fetching steps...");
                pb.enable_steady_tick(std::time::Duration::from_millis(80));

                let steps = api
                    .get_job_steps(job_number)
                    .await
                    .map_err(|e| anyhow!("Failed to fetch steps for job #{}: {}", job_number, e))?;

                let total_actions: usize = steps
                    .iter()
                    .flat_map(|s| &s.actions)
                    .filter(|a| a.output_url.is_some())
                    .count();
                pb.set_length(total_actions as u64);

                let mut all_logs: Vec<String> = Vec::new();
                let mut step_files: Vec<(String, usize)> = Vec::new();
                let mut fetched_count = 0usize;

                for (step_idx, step) in steps.iter().enumerate() {
                    if step_idx > 0 {
                        all_logs.push(String::new());
                    }

                    let mut step_logs: Vec<String> = Vec::new();
                    let mut step_has_output = false;

                    for action in &step.actions {
                        all_logs.push(action.name.clone());
                        step_logs.push(action.name.clone());

                        if let Some(output_url) = &action.output_url {
                            step_has_output = true;
                            match api.fetch_log_output_pub(output_url).await {
                                Ok(lines) => {
                                    for line in lines {
                                        if !line.is_empty() {
                                            all_logs.push(line.clone());
                                            step_logs.push(line);
                                        }
                                    }
                                }
                                Err(e) => {
                                    let msg = format!("[Error fetching logs: {}]", e);
                                    all_logs.push(msg.clone());
                                    step_logs.push(msg);
                                }
                            }

                            fetched_count += 1;
                            pb.set_position(fetched_count as u64);
                            pb.set_message(action.name.clone());
                        } else if action.status == "running" {
                            all_logs.push("[Waiting for output...]".to_string());
                        } else if action.status == "pending" {
                            all_logs.push("[Pending...]".to_string());
                        }

                        all_logs.push(String::new());
                    }

                    if step_has_output && (all_steps || step.status == "failed") {
                        let step_filename = format!(
                            "{}--step-{:02}-{}.log",
                            job_base,
                            step_idx + 1,
                            sanitize_name(&step.name)
                        );
                        let step_path = export_dir.join(&step_filename);
                        let step_content = step_logs.join("\n");
                        let step_line_count = step_logs.len();
                        std::fs::write(&step_path, step_content).map_err(|e| {
                            anyhow!("Failed to write {}: {}", step_filename, e)
                        })?;
                        step_files.push((step_filename, step_line_count));
                    }
                }

                let line_count = all_logs.len();
                let content = all_logs.join("\n");
                std::fs::write(&log_path, content)
                    .map_err(|e| anyhow!("Failed to write {}: {}", filename, e))?;
                pb.set_style(done_style);
                pb.finish_with_message(format!("{} lines - {}", line_count, filename));
                Ok::<(String, Vec<(String, usize)>), anyhow::Error>((filename, step_files))
            })
        })
        .collect();

    let mut filenames: Vec<String> = Vec::new();
    let mut job_step_files: std::collections::HashMap<String, Vec<(String, usize)>> =
        std::collections::HashMap::new();
    let mut errors = 0usize;
    for handle in handles {
        match handle.await {
            Ok(Ok((filename, step_files))) => {
                job_step_files.insert(filename.clone(), step_files);
                filenames.push(filename);
            }
            Ok(Err(e)) => {
                errors += 1;
                eprintln!("Error: {}", e);
            }
            Err(e) => {
                errors += 1;
                eprintln!("Task error: {}", e);
            }
        }
    }

    // Write summary.md
    if !filenames.is_empty() {
        filenames.sort();
        let checklist = filenames
            .iter()
            .map(|f| format!("- [ ] {}", f.trim_end_matches(".log")))
            .collect::<Vec<_>>()
            .join("\n");
        let rel_prefix = format!("ci-logs/{}/{}", today, pipeline.number);
        let file_list = std::iter::once(format!("- `rtk cat {}/summary.md`", rel_prefix))
            .chain(filenames.iter().flat_map(|f| {
                let mut entries = vec![format!("- `{}/{}`", rel_prefix, f)];
                if let Some(step_files) = job_step_files.get(f) {
                    for (step_file, line_count) in step_files {
                        entries.push(format!(
                            "  - `rtk log {}/{}` ({} lines)",
                            rel_prefix, step_file, line_count
                        ));
                    }
                }
                entries
            }))
            .collect::<Vec<_>>()
            .join("\n");
        let (title, jobs_heading, log_intro, log_footer) = if all_jobs {
            (
                "CI Job Logs",
                "Jobs",
                "Each job's full log is listed with its per-step log files nested below it. Use `rtk log` to read the log files.",
                "",
            )
        } else {
            (
                "CI Failures",
                "Failed jobs",
                "Each failed job's full log is listed with its per-step log files nested below it. Focus on the per-step logs first - ALWAYS  use `rtk log` for logs not `rtk grep` (e.g. `rtk log some.log`, `rtk cat somecat.txt`) to inspect them, since they're smaller and isolate the failing step.",
                "Check the individual log files for details on each failure. You can use the checklist above to track your investigation and resolution of each issue.",
            )
        };
        let summary = format!(
            "# {title} - Pipeline #{}\n\nBranch: `{branch}`\nCommit: {}\n\n## {jobs_heading}\n{checklist}\n\n## Log files\n{log_intro}\n{file_list}\n{log_footer}",
            pipeline.number,
            pipeline.vcs.commit_subject,
        );
        let summary_path = export_dir.join("summary.md");
        if let Err(e) = std::fs::write(&summary_path, &summary) {
            eprintln!("Warning: failed to write summary.md: {}", e);
        }
    }

    let exported = filenames.len();
    let summary_path = export_dir.join("summary.md");
    if errors > 0 {
        eprintln!(
            "{} {}(s) exported, see {} ({} error(s)).",
            exported,
            job_label,
            summary_path.display(),
            errors
        );
    } else {
        eprintln!(
            "{} {}(s) exported, see {}",
            exported,
            job_label,
            summary_path.display()
        );
    }

    Ok(())
}

#[tokio::main]
async fn main() -> Result<()> {
    // Check for -e / --export flag before setting up the TUI
    let args: Vec<String> = std::env::args().collect();
    let options = parse_cli_options(&args)?;
    let demo = options.demo;

    if options.export_mode && demo {
        eprintln!("Error: --export needs a real CircleCI token, so it cannot be used with --demo.");
        std::process::exit(1);
    }

    // Load configuration (demo mode needs none)
    let config = if demo {
        Config::demo()
    } else {
        match Config::load() {
            Ok(cfg) => cfg,
            Err(err) => {
                eprintln!("Failed to load configuration: {}", err);
                eprintln!("\nPlease create a .env file with the following variables:");
                eprintln!("  CIRCLECI_TOKEN=your_token_here");
                eprintln!("  PROJECT_SLUG=gh/owner/repo");
                eprintln!("\nOr run `circleci-tui --demo` to explore the UI with sample data.");
                std::process::exit(1);
            }
        }
    };

    if options.export_mode {
        if let Err(err) = run_export(config, options).await {
            eprintln!("Error: {}", err);
            std::process::exit(1);
        }
        return Ok(());
    }

    // Setup terminal
    enable_raw_mode()?;
    let mut stdout = io::stdout();
    execute!(
        stdout,
        EnterAlternateScreen,
        EnableMouseCapture,
        cursor::Hide
    )?;
    let backend = CrosstermBackend::new(stdout);
    let mut terminal = Terminal::new(backend)?;

    // Create app (now async)
    let mut app = match App::new(config, demo).await {
        Ok(app) => app,
        Err(err) => {
            // Restore terminal before showing error
            disable_raw_mode()?;
            execute!(
                terminal.backend_mut(),
                LeaveAlternateScreen,
                DisableMouseCapture,
                cursor::Show
            )?;

            eprintln!("Failed to initialize app: {}", err);
            std::process::exit(1);
        }
    };

    // Load initial data
    if let Err(err) = app.load_pipelines().await {
        // Restore terminal before showing error
        disable_raw_mode()?;
        execute!(
            terminal.backend_mut(),
            LeaveAlternateScreen,
            DisableMouseCapture,
            cursor::Show
        )?;

        eprintln!("Failed to load pipelines: {}", err);
        std::process::exit(1);
    }

    // Run app with async event loop
    let result = run_app(&mut app, &mut terminal).await;

    // Save preferences before exit
    if let Err(e) = app.save_preferences() {
        eprintln!("Warning: Failed to save preferences: {}", e);
    }

    // Restore terminal
    disable_raw_mode()?;
    execute!(
        terminal.backend_mut(),
        LeaveAlternateScreen,
        DisableMouseCapture,
        cursor::Show
    )?;

    // Handle any errors
    if let Err(err) = result {
        eprintln!("Error: {:?}", err);
        std::process::exit(1);
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::parse_cli_options;

    #[test]
    fn all_jobs_is_opt_in_and_works_with_branch_selection() {
        let args = ["circleci-tui", "-e", "-b", "test/totalenergieses"].map(String::from);
        assert!(!parse_cli_options(&args).unwrap().all_jobs);

        let args = [
            "circleci-tui",
            "-e",
            "-b",
            "test/totalenergieses",
            "--all-jobs",
        ]
        .map(String::from);
        let options = parse_cli_options(&args).unwrap();
        assert!(options.export_mode);
        assert!(options.all_jobs);
        assert!(!options.all_steps);
        assert_eq!(options.branch.as_deref(), Some("test/totalenergieses"));
    }

    #[test]
    fn all_jobs_requires_export_mode() {
        let args = ["circleci-tui", "--all-jobs"].map(String::from);
        assert!(parse_cli_options(&args).is_err());
    }
}
