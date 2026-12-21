mod api_usage;
mod blocks;
mod burn_rate;
mod cache;
mod claude_binary;
mod claude_update;
mod config;
mod config_migration;
mod context;
mod diag;
mod entry_cache;
mod format;
mod git;
mod http;
mod install;
mod paths;
mod pricing;
mod process;
mod rate_limits;
#[cfg(test)]
mod testutil;
mod timing;
mod transcript_scan;
mod types;
mod usage_pace;

use anyhow::{Context, Result};
use blocks::find_active_block;
use burn_rate::calculate_burn_rate;
use cache::{cleanup_stale_locks, try_get_cached, update_cache};
use chrono::Utc;
use clap::{Parser, Subcommand};
use config::{ElementGroup, StatusElement};
use context::calculate_context;
use format::burn_rate::{BurnRateDisplay, format_burn_rate_component};
use format::{
    format_api_metrics_group, format_block_info, format_context, format_directory_group,
    format_model, format_time_remaining_5h, format_time_remaining_7d, strip_emojis,
};
use paths::{Env, iter_jsonl_files};
use pricing::PricingFetcher;
use std::fs;
use std::io::{self, ErrorKind, IsTerminal, Read};
use std::path::Path;
use types::HookData;

// musl's mallocng is markedly slower than glibc's malloc on the transcript parse.
#[cfg(target_env = "musl")]
#[global_allocator]
static ALLOC: mimalloc::MiMalloc = mimalloc::MiMalloc;

#[derive(Parser)]
#[command(name = "ccusage-statusline-rs")]
#[command(version)]
#[command(about = "Claude Code usage statusline with live API integration", long_about = None)]
struct Cli {
    #[command(subcommand)]
    command: Option<Commands>,
}

#[derive(Subcommand)]
enum Commands {
    /// Install statusLine configuration (respects CLAUDE_CONFIG_DIR)
    Install {
        /// Seconds between Claude Code's own re-runs of the command
        #[arg(long, default_value_t = 5)]
        refresh_interval: u64,
    },
    /// Remove statusLine configuration (respects CLAUDE_CONFIG_DIR)
    Uninstall,
    /// Test the statusline with most recent transcript
    Test,
    /// Configure statusline elements and thresholds
    Config,
}

fn main() -> Result<()> {
    // Only fails if a provider is already installed, which cannot happen on the single
    // call in a fresh process.
    #[allow(deprecated)]
    rustls::crypto::ring::default_provider()
        .install_default()
        .expect("rustls crypto provider already installed");

    let cli = Cli::parse();

    match cli.command {
        Some(Commands::Install { refresh_interval }) => install::install(refresh_interval),
        Some(Commands::Uninstall) => install::uninstall(),
        Some(Commands::Test) => run_test_mode(),
        Some(Commands::Config) => config::run_config_menu(&Env::resolve()?),
        None => {
            let stdin = io::stdin();
            if stdin.is_terminal() {
                run_interactive_mode()
            } else {
                run_piped_mode()
            }
        }
    }
}

/// `session_id` arrives as untrusted stdin JSON and names the output-cache file;
/// a separator or `..` in it would place that file outside the cache dir.
fn cache_file_name(session_id: &str) -> String {
    let safe: String = session_id
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect();
    format!("{}.lock", safe)
}

fn run_piped_mode() -> Result<()> {
    let mut input = String::new();
    io::stdin()
        .read_to_string(&mut input)
        .context("Failed to read stdin")?;

    if input.is_empty() {
        eprintln!("No input provided");
        std::process::exit(1);
    }

    let hook_data: HookData = serde_json::from_str(&input).context("Failed to parse JSON input")?;

    let env = Env::resolve()?;
    let cache_path = env.cache_file(&cache_file_name(&hook_data.session_id));

    let statusline_config = config::StatuslineConfig::load_or_default(&env);
    cleanup_stale_locks(
        &env.cache_dir,
        statusline_config
            .cache
            .output_cache_secs,
    );

    if let Some(cached) = try_get_cached(
        &cache_path,
        &hook_data.transcript_path,
        statusline_config
            .cache
            .output_cache_secs,
        env.account
            .as_deref(),
    )? {
        println!("{}", cached);
        return Ok(());
    }

    let output = generate_statusline(&env, &hook_data, &statusline_config)?;
    println!("{}", output);

    // Cache update failure must not fail the process after output has been printed.
    // A missing transcript is expected (e.g. session not yet written to disk).
    if let Err(e) = update_cache(
        &cache_path,
        &hook_data.transcript_path,
        &output,
        env.account
            .as_deref(),
    ) {
        let is_not_found = e
            .chain()
            .any(|cause| {
                cause
                    .downcast_ref::<std::io::Error>()
                    .map(|io| io.kind() == ErrorKind::NotFound)
                    .unwrap_or(false)
            });
        if !is_not_found {
            warn!("Output cache update failed: {:#}", e);
        }
    }

    Ok(())
}

fn run_interactive_mode() -> Result<()> {
    let env = Env::resolve()?;
    let statusline_config = config::StatuslineConfig::load_or_default(&env);
    let hook_data = HookData::placeholder("", None);
    let output = generate_statusline(&env, &hook_data, &statusline_config)?;
    println!("{}", output);
    Ok(())
}

fn run_test_mode() -> Result<()> {
    let env = Env::resolve()?;

    let most_recent = iter_jsonl_files(&env.claude_paths)?
        .into_iter()
        .filter_map(|path| {
            fs::metadata(&path)
                .ok()
                .and_then(|m| {
                    m.modified()
                        .ok()
                })
                .map(|mtime| (path, mtime))
        })
        .max_by_key(|(_, mtime)| *mtime);

    let (transcript_path, _) =
        most_recent.context("No .jsonl files found in Claude directories")?;

    eprintln!("Testing with: {}", transcript_path.display());

    let mut hook_data = HookData::placeholder(
        "Opus 5",
        Some(types::Workspace {
            current_dir: std::env::current_dir()?
                .to_string_lossy()
                .to_string(),
        }),
    );
    hook_data.session_id = "test-session".to_string();
    hook_data.transcript_path = transcript_path
        .to_string_lossy()
        .to_string();

    let statusline_config = config::StatuslineConfig::load_or_default(&env);
    let output = generate_statusline(&env, &hook_data, &statusline_config)?;
    println!("{}", output);

    Ok(())
}

/// Generate statusline output
fn generate_statusline(
    env: &Env,
    hook_data: &HookData,
    statusline_config: &config::StatuslineConfig,
) -> Result<String> {
    if env
        .claude_paths
        .is_empty()
    {
        anyhow::bail!("No Claude data directories found");
    }

    let plan_type = api_usage::get_plan_type(env);
    let thresholds = &statusline_config.thresholds;

    // The three fetches are independent and each is bounded by the HTTP client's own
    // timeout. Run serially, a blackholed network costs their sum; concurrently, the
    // render waits only for the slowest.
    let (api_result, pricing, update_available) = timing::phase("fetches", || {
        std::thread::scope(|scope| {
            let api = scope.spawn(|| {
                if statusline_config.needs_api() {
                    timing::phase("api", || {
                        api_usage::fetch_usage(env, &statusline_config.cache)
                    })
                } else {
                    api_usage::ApiUsageResult::Unavailable
                }
            });
            let pricing =
                scope.spawn(|| timing::phase("pricing", || PricingFetcher::new(&env.cache_dir)));
            let update = scope.spawn(|| {
                timing::phase("update", || {
                    claude_update::check_update_available(env, statusline_config)
                })
            });

            (api.join(), pricing.join(), update.join())
        })
    });

    // A panicked worker is a bug, not a runtime condition; surface it rather than
    // rendering a plausible-looking line with a silently missing element.
    let api_result = api_result.map_err(|_| anyhow::anyhow!("API usage worker panicked"))?;
    let pricing = pricing.map_err(|_| anyhow::anyhow!("pricing worker panicked"))??;
    let update_available =
        update_available.map_err(|_| anyhow::anyhow!("update-check worker panicked"))?;

    let polled_api_usage = api_result
        .data()
        .cloned();

    let api_usage = rate_limits::merge_and_get_effective_usage(
        env,
        hook_data
            .rate_limits
            .as_ref(),
        polled_api_usage,
    )?;

    let five_hour_reset = api_usage
        .as_ref()
        .and_then(types::ApiUsageData::five_hour_reset);
    let block = timing::phase("block", || {
        find_active_block(&env.claude_paths, &pricing, &env.cache_dir, five_hour_reset)
    })?;
    let burn_rate = calculate_burn_rate(block.as_ref(), api_usage.as_ref(), thresholds, Utc::now());
    let context_info = timing::phase("context", || calculate_context(env, hook_data))?;
    let git_branch = hook_data
        .workspace
        .as_ref()
        .filter(|_| {
            statusline_config
                .enabled_elements
                .contains(&StatusElement::GitBranch)
        })
        .and_then(|workspace| {
            timing::phase("git", || {
                git::current_branch(Path::new(&workspace.current_dir))
            })
        });

    let inputs = RenderInputs {
        hook_data,
        git_branch,
        block,
        burn_rate,
        context_info,
        api_usage,
        api_error_label: api_result.error_label(),
        plan_type,
        update_available,
    };

    let output = render_elements(&inputs, statusline_config).join(" │ ");
    if statusline_config.show_emojis {
        Ok(output)
    } else {
        Ok(strip_emojis(&output))
    }
}

/// Everything a render reads, gathered before any element is formatted.
struct RenderInputs<'a> {
    hook_data: &'a HookData,
    git_branch: Option<String>,
    block: Option<types::ActiveBlock>,
    burn_rate: types::BurnRate,
    context_info: Option<types::ContextInfo>,
    api_usage: Option<types::ApiUsageData>,
    api_error_label: Option<&'static str>,
    plan_type: types::PlanType,
    update_available: Option<String>,
}

fn render_elements(
    inputs: &RenderInputs,
    statusline_config: &config::StatuslineConfig,
) -> Vec<String> {
    let thresholds = &statusline_config.thresholds;
    let enabled = &statusline_config.enabled_elements;

    let mut groups: Vec<ElementGroup> = Vec::new();
    for group in enabled
        .iter()
        .map(StatusElement::group)
    {
        if !groups.contains(&group) {
            groups.push(group);
        }
    }

    let mut parts = Vec::new();
    for group in groups {
        match group {
            ElementGroup::Model => {
                let hook = &inputs.hook_data;
                let name = if enabled.contains(&StatusElement::Model) {
                    hook.model
                        .display_name
                        .as_str()
                } else {
                    ""
                };
                let name = format_model(
                    name,
                    hook.effort
                        .as_ref()
                        .filter(|_| enabled.contains(&StatusElement::ModelEffort))
                        .map(|e| {
                            e.level
                                .as_str()
                        }),
                );
                if !name.is_empty() {
                    parts.push(format!("🤖{}", name));
                }
            }
            ElementGroup::BlockCost => {
                parts.push(format!(
                    "💰{}",
                    format_block_info(
                        inputs
                            .block
                            .as_ref()
                    )
                ));
            }
            ElementGroup::TimeRemaining5h => {
                if let Some(time) = format_time_remaining_5h(
                    inputs
                        .block
                        .as_ref(),
                    inputs
                        .api_usage
                        .as_ref(),
                    inputs.plan_type,
                ) {
                    parts.push(time);
                }
            }
            ElementGroup::TimeRemaining7d => {
                if let Some(time) = format_time_remaining_7d(
                    inputs
                        .api_usage
                        .as_ref(),
                    inputs.plan_type,
                ) {
                    parts.push(time);
                }
            }
            ElementGroup::BurnRate => {
                let has_rate = enabled.contains(&StatusElement::BurnRate);
                let has_eta = enabled.contains(&StatusElement::BurnRateEta);
                if let Some(s) =
                    BurnRateDisplay::from_elements(has_rate, has_eta).and_then(|display| {
                        format_burn_rate_component(
                            &inputs.burn_rate,
                            inputs.plan_type,
                            display,
                            thresholds,
                        )
                    })
                {
                    parts.push(s);
                }
            }
            ElementGroup::Context => {
                if let Some(ctx) = inputs
                    .context_info
                    .as_ref()
                {
                    parts.push(format!("🧠{}", format_context(ctx, thresholds)));
                }
            }
            ElementGroup::ApiMetrics => {
                if let Some(s) = format_api_metrics_group(
                    enabled,
                    inputs.api_error_label,
                    inputs
                        .api_usage
                        .as_ref(),
                ) {
                    parts.push(s);
                }
            }
            ElementGroup::Update => {
                if let Some(new_version) = inputs
                    .update_available
                    .as_ref()
                {
                    parts.push(format!("🔼{}", new_version));
                }
            }
            ElementGroup::Directory => {
                let dir = inputs
                    .hook_data
                    .workspace
                    .as_ref()
                    .filter(|_| enabled.contains(&StatusElement::Directory))
                    .map(|workspace| {
                        workspace
                            .current_dir
                            .as_str()
                    });
                if let Some(s) = format_directory_group(
                    dir,
                    inputs
                        .git_branch
                        .as_deref(),
                ) {
                    parts.push(s);
                }
            }
        }
    }

    parts
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::{DateTime, Duration, Utc};
    use std::io::Write;
    use std::path::{Path, PathBuf};

    /// Past blocks.rs's bisect threshold, so the cold render seeks instead of reading
    /// the transcript whole.
    const LONG_TRANSCRIPT_BYTES: usize = 300 * 1024;

    fn usage_line(ts: DateTime<Utc>, id: &str) -> String {
        format!(
            r#"{{"timestamp":"{}","requestId":"r{id}","message":{{"id":"m{id}","model":"claude-opus-5","usage":{{"input_tokens":900,"output_tokens":120,"cache_creation_input_tokens":400,"cache_read_input_tokens":18000}}}}}}"#,
            ts.to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
        )
    }

    /// A tool result: no usage, and far longer than the entries that carry one, which is
    /// the ratio the parse is tuned for.
    fn filler_line(ts: DateTime<Utc>, id: &str) -> String {
        format!(
            r#"{{"timestamp":"{}","type":"tool_result","content":"{}"}}"#,
            ts.to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
            "x".repeat(400 + id.len())
        )
    }

    /// A transcript of at least `min_bytes`, every entry inside the 12-hour lookback.
    fn write_transcript(path: &Path, min_bytes: usize, now: DateTime<Utc>) {
        std::fs::create_dir_all(
            path.parent()
                .unwrap(),
        )
        .unwrap();
        let mut file = std::fs::File::create(path).unwrap();
        let mut written = 0usize;
        let mut i = 0u32;
        while written < min_bytes {
            let ts = now - Duration::minutes(i64::from(600 - i.min(590)));
            let line = if i.is_multiple_of(30) {
                usage_line(ts, &format!("{}-{i}", path.display()))
            } else {
                filler_line(ts, &i.to_string())
            };
            writeln!(file, "{}", line).unwrap();
            written += line.len() + 1;
            i += 1;
        }
    }

    /// A price table naming the fixture's model, fresh enough that no fetch is attempted.
    fn seed_pricing(env: &Env) {
        let table = serde_json::json!({
            "timestamp": Utc::now().timestamp(),
            "models": {
                "claude-opus-5": {
                    "input_cost_per_token": 5e-6,
                    "output_cost_per_token": 25e-6,
                    "cache_creation_input_token_cost": 6.25e-6,
                    "cache_read_input_token_cost": 5e-7,
                }
            }
        });
        cache::write_json_atomic(&env.cache_file("pricing.json"), &table).unwrap();
    }

    /// Sessions across two projects, one with a sub-agent transcript beneath it.
    /// Returns the long transcript, which is also the one the hook data points at.
    fn build_projects(env: &Env) -> PathBuf {
        let projects = &env.claude_paths[0];
        let now = Utc::now();

        let long = projects.join("project-a/session-1.jsonl");
        write_transcript(&long, LONG_TRANSCRIPT_BYTES, now);
        write_transcript(
            &projects.join("project-a/session-1/subagents/agent-1.jsonl"),
            8 * 1024,
            now,
        );
        write_transcript(&projects.join("project-b/session-2.jsonl"), 16 * 1024, now);

        long
    }

    fn fixture_config() -> config::StatuslineConfig {
        config::StatuslineConfig {
            enabled_elements: vec![
                StatusElement::Model,
                StatusElement::BlockCost,
                StatusElement::Context,
                StatusElement::Directory,
            ],
            ..config::StatuslineConfig::default()
        }
    }

    #[test]
    fn test_performance_under_20ms() {
        let root = paths::test_scratch_dir("perf");
        let env = Env::under(&root).unwrap();
        seed_pricing(&env);
        let transcript = build_projects(&env);

        let mut hook_data = HookData::placeholder(
            "Opus 5",
            Some(types::Workspace {
                current_dir: root
                    .to_string_lossy()
                    .to_string(),
            }),
        );
        hook_data.transcript_path = transcript
            .to_string_lossy()
            .to_string();
        let statusline_config = fixture_config();

        generate_statusline(&env, &hook_data, &statusline_config).expect("cold render");

        let mut file = std::fs::OpenOptions::new()
            .append(true)
            .open(&transcript)
            .unwrap();
        writeln!(file, "{}", usage_line(Utc::now(), "appended")).unwrap();
        drop(file);

        generate_statusline(&env, &hook_data, &statusline_config).expect("render after append");

        let iterations = 10;
        let mut total_duration = std::time::Duration::ZERO;
        for _ in 0..iterations {
            let start = std::time::Instant::now();
            generate_statusline(&env, &hook_data, &statusline_config).expect("timed render");
            total_duration += start.elapsed();
        }

        let avg_ms = total_duration.as_millis() / iterations as u128;
        eprintln!(
            "Average execution time: {}us",
            total_duration.as_micros() / iterations as u128
        );
        let threshold = if cfg!(debug_assertions) { 100 } else { 20 };
        assert!(
            avg_ms <= threshold,
            "Average {}ms exceeds {}ms target",
            avg_ms,
            threshold
        );
    }
}
