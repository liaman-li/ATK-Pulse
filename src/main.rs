// SPDX-License-Identifier: GPL-3.0-or-later
#![forbid(unsafe_code)]
use atk_pulse_replay::{estimate, input};

use chrono::SecondsFormat;
use serde::Serialize;
use std::{
    env,
    error::Error,
    ffi::OsString,
    io::{self, BufWriter, Write},
    path::PathBuf,
    process::ExitCode,
};

use estimate::{Cycle, Estimator, Time};
use input::{Failure, Link, Sample};

type Result<T> = std::result::Result<T, Box<dyn Error>>;
const USAGE: &str = "ATK-Pulse replay (read-only, paired F1 V2 Ultimate)\n\
Usage: atk-pulse-replay --samples <V2.csv> --links <device_links.json>\n\
       [--endpoint <uid>] [--through <RFC3339>]\n\
       [--events <JSONL> ... --events-since <RFC3339>]\n\
Emits JSON Lines to stdout. The two data paths and any event files are opened read-only.";

#[derive(Default)]
struct Args {
    samples: Option<PathBuf>,
    links: Option<PathBuf>,
    endpoint: Option<String>,
    through: Option<Time>,
    events: Vec<PathBuf>,
    events_since: Option<Time>,
}

fn utf8(value: OsString) -> Result<String> {
    value
        .into_string()
        .map_err(|_| "Expected a Unicode argument.".into())
}

fn args() -> Result<Option<Args>> {
    let mut args = env::args_os().skip(1);
    let mut parsed = Args::default();
    while let Some(flag) = args.next() {
        let flag = utf8(flag)?;
        if flag == "--help" || flag == "-h" {
            return Ok(None);
        }
        let value = args
            .next()
            .ok_or_else(|| format!("Missing argument for {flag}"))?;
        match flag.as_str() {
            "--samples" if parsed.samples.is_none() => parsed.samples = Some(value.into()),
            "--links" if parsed.links.is_none() => parsed.links = Some(value.into()),
            "--endpoint" if parsed.endpoint.is_none() => parsed.endpoint = Some(utf8(value)?),
            "--through" if parsed.through.is_none() => {
                parsed.through = Some(input::parse_time(&utf8(value)?)?)
            }
            "--events" => parsed.events.push(value.into()),
            "--events-since" if parsed.events_since.is_none() => {
                parsed.events_since = Some(input::parse_time(&utf8(value)?)?)
            }
            _ => return Err(format!("Unknown or repeated argument {flag}").into()),
        }
    }
    if parsed.samples.is_none()
        || parsed.links.is_none()
        || parsed.events.is_empty() != parsed.events_since.is_none()
    {
        return Err("Both --samples and --links are required. Supply --events-since together with --events.".into());
    }
    if let (Some(start), Some(stop)) = (parsed.events_since, parsed.through)
        && start > stop
    {
        return Err("--events-since must not be later than --through.".into());
    }
    Ok(Some(parsed))
}

#[derive(Clone, Serialize)]
struct Reading {
    kind: &'static str,
    query_id: String,
    at: String,
    source_line: Option<usize>,
    outcome: String,
    link_mode: String,
    endpoint_uid: Option<String>,
    profile_uid: String,
    display_percent: i32,
    filtered_mv: Option<i32>,
    cycle_start: String,
    daily_drain: String,
    sag_pending: bool,
    charge_held: bool,
    full_qualified: bool,
    raw_mv: Option<i32>,
    firmware_percent: i32,
    cached: bool,
}

fn stamp(at: Time) -> String {
    at.to_rfc3339_opts(SecondsFormat::Micros, false)
}

fn write_line(out: &mut impl Write, reading: &Reading) -> Result<()> {
    serde_json::to_writer(&mut *out, reading)?;
    out.write_all(b"\n")?;
    Ok(())
}

fn write_failures<'a>(
    out: &mut impl Write,
    prior: Option<&Reading>,
    failures: &mut std::iter::Peekable<std::slice::Iter<'a, Failure>>,
    before: Option<Time>,
) -> Result<()> {
    while failures
        .peek()
        .is_some_and(|failure| before.is_none_or(|stop| failure.at < stop))
    {
        let failure = failures.next().unwrap();
        let Some(prior) = prior else {
            return Err(
                "An event precedes all selected samples, so there is no cached reading to replay."
                    .into(),
            );
        };
        let mut row = prior.clone();
        row.at = stamp(failure.at);
        row.query_id.clone_from(&failure.query_id);
        row.kind = "failed_query";
        row.source_line = None;
        row.outcome.clone_from(&failure.outcome);
        row.link_mode = failure
            .link_mode
            .as_deref()
            .filter(|mode| !mode.is_empty())
            .unwrap_or("unknown")
            .into();
        row.endpoint_uid = failure.device_uid.clone().filter(|uid| !uid.is_empty());
        row.cached = true;
        write_line(out, &row)?;
    }
    Ok(())
}

fn replay(args: Args, mut out: impl Write) -> Result<()> {
    let link = Link::read(&args.links.unwrap(), args.endpoint.as_deref())?;
    let samples = input::samples(&args.samples.unwrap(), &link, args.through)?;
    let failed = match args.events_since {
        Some(since) => input::failures(&args.events, &link, since, args.through)?,
        None => Vec::new(),
    };
    let mut failures = failed.iter().peekable();
    let mut estimator = Estimator::default();
    let mut cycle = None;
    let mut prior = None;
    for Sample {
        at,
        source_line,
        query_id,
        endpoint_uid,
        link_mode,
        firmware,
        mv,
        link_byte,
        ..
    } in samples
    {
        write_failures(&mut out, prior.as_ref(), &mut failures, Some(at))?;
        let result = estimator.step(at, mv, firmware, link_byte);
        let display = result.estimated_percent.unwrap_or(firmware);
        let period = cycle.get_or_insert_with(|| Cycle::new(at, display, result.charge_held));
        period.step(at, display, result);
        let reading = Reading {
            kind: "sample",
            query_id,
            at: stamp(at),
            source_line: Some(source_line),
            outcome: "success".into(),
            link_mode,
            endpoint_uid: Some(endpoint_uid),
            profile_uid: link.wired_uid.clone(),
            display_percent: display,
            filtered_mv: result.filtered_mv,
            cycle_start: stamp(period.start),
            daily_drain: estimate::daily_drain(period.start, at, period.start_percent() - display),
            sag_pending: result.sag_pending,
            charge_held: result.charge_held,
            full_qualified: result.full_qualified,
            raw_mv: mv,
            firmware_percent: firmware,
            cached: false,
        };
        write_line(&mut out, &reading)?;
        prior = Some(reading);
    }
    write_failures(&mut out, prior.as_ref(), &mut failures, None)?;
    out.flush()?;
    Ok(())
}

fn main() -> ExitCode {
    let result = args().and_then(|args| match args {
        Some(args) => replay(args, BufWriter::new(io::stdout().lock())),
        None => {
            println!("{USAGE}");
            Ok(())
        }
    });
    if let Err(error) = result {
        eprintln!("atk-pulse-replay: {error}\n{USAGE}");
        ExitCode::FAILURE
    } else {
        ExitCode::SUCCESS
    }
}
