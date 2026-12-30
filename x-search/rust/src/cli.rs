use std::path::PathBuf;

use crate::error::SearchError;
use crate::lease::{
    DEFAULT_LEASE_TTL_SECS, LeaseAcquireOptions, LeaseCommand, LeaseReleaseOptions,
    LeaseStatusOptions, validate_bound_pid, validate_holder_label, validate_lease_token,
    validate_ttl_secs,
};
use crate::query::{MAX_RESULTS_UPPER_BOUND, ProviderChoice, SearchRequest, SearchTab};

pub const WRITE_SUBCOMMANDS: &[&str] = &[
    "post",
    "reply",
    "quote",
    "retweet",
    "unretweet",
    "like",
    "unlike",
    "follow",
    "unfollow",
    "bookmark",
    "unbookmark",
    "favorite",
    "unfavorite",
    "delete",
    "article-publish",
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DoctorOptions {
    pub config_path: Option<PathBuf>,
    pub lease_token: Option<String>,
    pub online: bool,
    pub json: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Command {
    Search(Box<SearchRequest>),
    Doctor(DoctorOptions),
    Lease(LeaseCommand),
    Help,
    Version,
}

#[must_use]
pub fn help_text() -> &'static str {
    concat!(
        "x-search — Read-only X (Twitter) search CLI\n\n",
        "USAGE:\n",
        "  x-search [OPTIONS] [--] [QUERY]\n",
        "  x-search search [OPTIONS] [--] [QUERY]\n",
        "  x-search lease <acquire|release|status> [OPTIONS]\n",
        "  x-search doctor [--config <PATH>] [--online [--lease-token <TOKEN>]] [--json]\n\n",
        "OPTIONS:\n",
        "  -t, --tab <TAB>              top | latest | photos | videos (default: top)\n",
        "      --from <HANDLE>          Filter tweets from author handle\n",
        "      --to <HANDLE>            Filter tweets to recipient handle\n",
        "      --lang <CODE>            Filter by language code (e.g. en, zh)\n",
        "      --since <YYYY-MM-DD>     Start date (inclusive)\n",
        "      --until <YYYY-MM-DD>     End date (exclusive, YYYY-MM-DD)\n",
        "      --has <TYPE>             links | images | videos | media (repeatable)\n",
        "      --exclude <TYPE>         retweets | replies | links (repeatable)\n",
        "      --min-likes <N>          Minimum likes (min_faves:N)\n",
        "      --min-retweets <N>       Minimum retweets (min_retweets:N)\n",
        "  -n, --max <N>                Max results 1..=50 (default from config: 15)\n",
        "      --provider <PROVIDER>    auto | twitter_cli | xai (default: auto)\n",
        "      --lease-token <TOKEN>    32-char hex session lease token (before '--')\n",
        "      --config <PATH>          Explicit local config JSON path\n",
        "      --json                   Emit unified JSON output\n",
        "      --dry-run                Validate and print composed query without network\n",
        "  -h, --help                   Show this help text\n",
        "  -V, --version                Show version\n"
    )
}

fn next_value(args: &[String], idx: &mut usize, flag: &str) -> Result<String, SearchError> {
    if *idx + 1 >= args.len() {
        return Err(SearchError::Usage(format!(
            "Option {flag} requires a value"
        )));
    }
    *idx += 1;
    Ok(args[*idx].clone())
}

fn split_opt(arg: &str) -> (&str, Option<&str>) {
    if let Some((k, v)) = arg.split_once('=') {
        (k, Some(v))
    } else {
        (arg, None)
    }
}

fn take_opt_val(
    inline: Option<&str>,
    args: &[String],
    idx: &mut usize,
    flag: &str,
) -> Result<String, SearchError> {
    match inline {
        Some(v) => Ok(v.to_string()),
        None => next_value(args, idx, flag),
    }
}

fn parse_doctor(args: &[String]) -> Result<Command, SearchError> {
    let mut opts = DoctorOptions {
        config_path: None,
        lease_token: None,
        online: false,
        json: false,
    };
    let mut idx = 0;
    while idx < args.len() {
        let (flag, inline) = split_opt(&args[idx]);
        match flag {
            "-h" | "--help" => return Ok(Command::Help),
            "-V" | "--version" => return Ok(Command::Version),
            "--online" => {
                if inline.is_some() {
                    return Err(SearchError::Usage("--online takes no value".to_string()));
                }
                opts.online = true;
            }
            "--json" => {
                if inline.is_some() {
                    return Err(SearchError::Usage("--json takes no value".to_string()));
                }
                opts.json = true;
            }
            "--config" => {
                let v = take_opt_val(inline, args, &mut idx, "--config")?;
                opts.config_path = Some(PathBuf::from(v));
            }
            "--lease-token" => {
                let v = take_opt_val(inline, args, &mut idx, "--lease-token")?;
                opts.lease_token = Some(validate_lease_token(&v, "--lease-token")?);
            }
            other => {
                return Err(SearchError::Usage(format!(
                    "Unknown argument for doctor: '{other}'"
                )));
            }
        }
        idx += 1;
    }
    if opts.lease_token.is_some() && !opts.online {
        return Err(SearchError::Usage(
            "Option --lease-token for doctor requires --online".to_string(),
        ));
    }
    Ok(Command::Doctor(opts))
}

fn parse_lease(args: &[String]) -> Result<Command, SearchError> {
    let Some(sub) = args.first().map(String::as_str) else {
        return Err(SearchError::Usage(
            "Missing lease subcommand: expected acquire, release, or status".to_string(),
        ));
    };
    match sub {
        "-h" | "--help" => Ok(Command::Help),
        "-V" | "--version" => Ok(Command::Version),
        "acquire" => {
            let mut opts = LeaseAcquireOptions {
                holder: None,
                ttl_secs: DEFAULT_LEASE_TTL_SECS,
                pid: None,
                config_path: None,
                json: false,
            };
            let rest = &args[1..];
            let mut idx = 0;
            while idx < rest.len() {
                let (flag, inline) = split_opt(&rest[idx]);
                match flag {
                    "-h" | "--help" => return Ok(Command::Help),
                    "-V" | "--version" => return Ok(Command::Version),
                    "--holder" => {
                        let v = take_opt_val(inline, rest, &mut idx, "--holder")?;
                        opts.holder = Some(validate_holder_label(&v, "--holder")?);
                    }
                    "--ttl" => {
                        let v = take_opt_val(inline, rest, &mut idx, "--ttl")?;
                        opts.ttl_secs = validate_ttl_secs(&v)?;
                    }
                    "--pid" => {
                        let v = take_opt_val(inline, rest, &mut idx, "--pid")?;
                        opts.pid = Some(validate_bound_pid(&v)?);
                    }
                    "--config" => {
                        let v = take_opt_val(inline, rest, &mut idx, "--config")?;
                        opts.config_path = Some(PathBuf::from(v));
                    }
                    "--json" => {
                        if inline.is_some() {
                            return Err(SearchError::Usage("--json takes no value".to_string()));
                        }
                        opts.json = true;
                    }
                    other => {
                        return Err(SearchError::Usage(format!(
                            "Unknown argument for lease acquire: '{other}'"
                        )));
                    }
                }
                idx += 1;
            }
            Ok(Command::Lease(LeaseCommand::Acquire(opts)))
        }
        "release" => {
            let mut token: Option<String> = None;
            let mut config_path: Option<PathBuf> = None;
            let mut json = false;
            let rest = &args[1..];
            let mut idx = 0;
            while idx < rest.len() {
                let (flag, inline) = split_opt(&rest[idx]);
                match flag {
                    "-h" | "--help" => return Ok(Command::Help),
                    "-V" | "--version" => return Ok(Command::Version),
                    "--token" => {
                        let v = take_opt_val(inline, rest, &mut idx, "--token")?;
                        token = Some(validate_lease_token(&v, "--token")?);
                    }
                    "--config" => {
                        let v = take_opt_val(inline, rest, &mut idx, "--config")?;
                        config_path = Some(PathBuf::from(v));
                    }
                    "--json" => {
                        if inline.is_some() {
                            return Err(SearchError::Usage("--json takes no value".to_string()));
                        }
                        json = true;
                    }
                    other => {
                        return Err(SearchError::Usage(format!(
                            "Unknown argument for lease release: '{other}'"
                        )));
                    }
                }
                idx += 1;
            }
            let Some(token) = token else {
                return Err(SearchError::Usage(
                    "lease release requires --token <TOKEN>".to_string(),
                ));
            };
            Ok(Command::Lease(LeaseCommand::Release(LeaseReleaseOptions {
                token,
                config_path,
                json,
            })))
        }
        "status" => {
            let mut opts = LeaseStatusOptions {
                config_path: None,
                json: false,
            };
            let rest = &args[1..];
            let mut idx = 0;
            while idx < rest.len() {
                let (flag, inline) = split_opt(&rest[idx]);
                match flag {
                    "-h" | "--help" => return Ok(Command::Help),
                    "-V" | "--version" => return Ok(Command::Version),
                    "--config" => {
                        let v = take_opt_val(inline, rest, &mut idx, "--config")?;
                        opts.config_path = Some(PathBuf::from(v));
                    }
                    "--json" => {
                        if inline.is_some() {
                            return Err(SearchError::Usage("--json takes no value".to_string()));
                        }
                        opts.json = true;
                    }
                    other => {
                        return Err(SearchError::Usage(format!(
                            "Unknown argument for lease status: '{other}'"
                        )));
                    }
                }
                idx += 1;
            }
            Ok(Command::Lease(LeaseCommand::Status(opts)))
        }
        other => Err(SearchError::Usage(format!(
            "Unknown lease subcommand '{other}': expected acquire, release, or status"
        ))),
    }
}

pub fn parse_args(args: &[String]) -> Result<Command, SearchError> {
    if args.is_empty() {
        return Err(SearchError::Usage(
            "Missing query or subcommand (run 'x-search --help' for usage)".to_string(),
        ));
    }

    let mut start_idx = 0usize;
    let first = args[0].as_str();
    if first == "doctor" {
        return parse_doctor(&args[1..]);
    }
    if first == "lease" {
        return parse_lease(&args[1..]);
    }
    if first == "search" {
        start_idx = 1;
    } else if !first.starts_with('-') {
        let lower = first.to_ascii_lowercase();
        if WRITE_SUBCOMMANDS.contains(&lower.as_str()) {
            return Err(SearchError::Usage(format!(
                "Read-only CLI: write subcommand '{first}' is forbidden"
            )));
        }
    }

    let mut tab = SearchTab::Top;
    let mut from: Option<String> = None;
    let mut to: Option<String> = None;
    let mut lang: Option<String> = None;
    let mut since: Option<String> = None;
    let mut until: Option<String> = None;
    let mut has: Vec<String> = Vec::new();
    let mut exclude: Vec<String> = Vec::new();
    let mut min_likes: Option<u64> = None;
    let mut min_retweets: Option<u64> = None;
    let mut max: Option<usize> = None;
    let mut provider = ProviderChoice::Auto;
    let mut config_path: Option<PathBuf> = None;
    let mut lease_token: Option<String> = None;
    let mut json = false;
    let mut dry_run = false;
    let mut query_parts: Vec<String> = Vec::new();

    let mut idx = start_idx;
    let mut after_double_dash = false;
    while idx < args.len() {
        let raw = &args[idx];
        if after_double_dash {
            query_parts.push(raw.clone());
            idx += 1;
            continue;
        }
        if raw == "--" {
            after_double_dash = true;
            idx += 1;
            continue;
        }
        if !raw.starts_with('-') || raw == "-" {
            query_parts.push(raw.clone());
            idx += 1;
            continue;
        }

        let (flag, inline) = split_opt(raw);
        match flag {
            "-h" | "--help" => return Ok(Command::Help),
            "-V" | "--version" => return Ok(Command::Version),
            "--cursor" => {
                return Err(SearchError::Usage(
                    "Option --cursor is not supported (read-only single-page search only; use -n up to 50)"
                        .to_string(),
                ));
            }
            "-t" | "--tab" => {
                let v = take_opt_val(inline, args, &mut idx, flag)?;
                tab = SearchTab::parse(&v)?;
            }
            "--from" => {
                from = Some(take_opt_val(inline, args, &mut idx, "--from")?);
            }
            "--to" => {
                to = Some(take_opt_val(inline, args, &mut idx, "--to")?);
            }
            "--lang" => {
                lang = Some(take_opt_val(inline, args, &mut idx, "--lang")?);
            }
            "--since" => {
                since = Some(take_opt_val(inline, args, &mut idx, "--since")?);
            }
            "--until" => {
                until = Some(take_opt_val(inline, args, &mut idx, "--until")?);
            }
            "--has" => {
                has.push(take_opt_val(inline, args, &mut idx, "--has")?);
            }
            "--exclude" => {
                exclude.push(take_opt_val(inline, args, &mut idx, "--exclude")?);
            }
            "--min-likes" => {
                let v = take_opt_val(inline, args, &mut idx, "--min-likes")?;
                let parsed: u64 = v.trim().parse().map_err(|_| {
                    SearchError::Usage(format!(
                        "Invalid --min-likes value '{v}'; expected non-negative integer"
                    ))
                })?;
                min_likes = Some(parsed);
            }
            "--min-retweets" => {
                let v = take_opt_val(inline, args, &mut idx, "--min-retweets")?;
                let parsed: u64 = v.trim().parse().map_err(|_| {
                    SearchError::Usage(format!(
                        "Invalid --min-retweets value '{v}'; expected non-negative integer"
                    ))
                })?;
                min_retweets = Some(parsed);
            }
            "-n" | "--max" => {
                let v = take_opt_val(inline, args, &mut idx, flag)?;
                let parsed: usize = v.trim().parse().map_err(|_| {
                    SearchError::Usage(format!(
                        "Invalid {flag} value '{v}'; expected integer 1..={MAX_RESULTS_UPPER_BOUND}"
                    ))
                })?;
                if parsed == 0 || parsed > MAX_RESULTS_UPPER_BOUND {
                    return Err(SearchError::Usage(format!(
                        "Invalid {flag} value {parsed}; expected 1..={MAX_RESULTS_UPPER_BOUND}"
                    )));
                }
                max = Some(parsed);
            }
            "--provider" => {
                let v = take_opt_val(inline, args, &mut idx, "--provider")?;
                provider = ProviderChoice::parse(&v)?;
            }
            "--config" => {
                let v = take_opt_val(inline, args, &mut idx, "--config")?;
                config_path = Some(PathBuf::from(v));
            }
            "--lease-token" => {
                let v = take_opt_val(inline, args, &mut idx, "--lease-token")?;
                lease_token = Some(validate_lease_token(&v, "--lease-token")?);
            }
            "--json" => {
                if inline.is_some() {
                    return Err(SearchError::Usage("--json takes no value".to_string()));
                }
                json = true;
            }
            "--dry-run" => {
                if inline.is_some() {
                    return Err(SearchError::Usage("--dry-run takes no value".to_string()));
                }
                dry_run = true;
            }
            other => {
                return Err(SearchError::Usage(format!("Unknown option: '{other}'")));
            }
        }
        idx += 1;
    }

    Ok(Command::Search(Box::new(SearchRequest {
        query: query_parts.join(" "),
        tab,
        from,
        to,
        lang,
        since,
        until,
        has,
        exclude,
        min_likes,
        min_retweets,
        max,
        provider,
        config_path,
        lease_token,
        json,
        dry_run,
    })))
}
