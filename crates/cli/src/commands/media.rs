use super::*;

// ── Re-encoding a video (doc "Re-encoding a video") ──

/// `mf media reencode FILE --out OUT` (`core::reencode`). Needs no daemon.
pub fn reencode(
    file: &Path,
    out: &Path,
    target: metafolder_core::reencode::Target,
    try_card: bool,
    progress: bool,
) -> Result<i32, CliError> {
    let total = if progress { metafolder_core::reencode::duration(file) } else { None };
    let mut report = |seconds: f64| {
        if progress {
            // Unknown, the total is the position itself: the bar stays full
            // rather than lie.
            let all = total.unwrap_or(seconds).max(seconds);
            println!("progress {seconds:.1}/{all:.1}");
        }
    };
    let outcome = metafolder_core::reencode::reencode(
        file,
        out,
        target,
        try_card,
        &mut report,
        &std::sync::atomic::AtomicBool::new(false),
    )
    .map_err(CliError::Op)?;
    if let Some(why) = &outcome.card_failure {
        eprintln!("the graphics card could not encode it, the processor did: {why}");
    }
    let by = if outcome.by_card { "the graphics card" } else { "the processor" };
    eprintln!("{} ({}, by {by})", out.display(), target.codec.name());
    Ok(0)
}

/// `mf media reencode -i UUID… | -q QUERY` (`core::reencode::reencode_videos`):
/// every video selected, beside its original. `-i` takes the ones named as they
/// are; `-q` leaves out those already re-encoded and the re-encodings.
pub fn reencode_records(
    ctx: &Ctx,
    uuids: &[String],
    query: Option<&str>,
    target: metafolder_core::reencode::Target,
    try_card: bool,
    progress: bool,
) -> Result<i32, CliError> {
    use metafolder_core::reencode;
    let repo = Uuid::parse_str(&repo_id(ctx)?)
        .map_err(|_| CliError::Op("the daemon named an invalid repository".into()))?;
    let (ir, fresh_only) = match query {
        Some(q) => {
            let parsed =
                dsl::parse_query(q).map_err(|e| CliError::Usage(format!("invalid query: {e}")))?;
            (serde_json::to_value(parsed).expect("query serializes"), true)
        }
        None => {
            let mut hex = Vec::new();
            for u in uuids {
                let uuid = Uuid::parse_str(u)
                    .map_err(|_| CliError::Usage(format!("invalid metarecord UUID: '{u}'")))?;
                hex.push(uuid.as_simple().to_string());
            }
            (json!({"type": "uuid_in", "uuids": hex}), false)
        }
    };
    let videos = reencode::videos(&ctx.client, repo, &ir, fresh_only).map_err(CliError::Op)?;
    if videos.is_empty() {
        eprintln!("no video to re-encode");
        return Ok(0);
    }
    let stop = std::sync::atomic::AtomicBool::new(false);
    let count = videos.len();
    let mut report = |step: reencode::Step| {
        if progress {
            let all = step.total.unwrap_or(step.seconds).max(step.seconds);
            println!(
                "progress {}/{count} {:.1}/{all:.1} {}",
                step.index + 1,
                step.seconds,
                step.video.path.display()
            );
        }
    };
    let run =
        reencode::reencode_videos(&ctx.client, repo, &videos, target, try_card, &mut report, &stop)
            .map_err(CliError::Op)?;
    for placed in &run.placed {
        let by = if placed.outcome.by_card { "the graphics card" } else { "the processor" };
        eprintln!("{} ({}, by {by})", placed.path.display(), target.codec.name());
        println!("{}", placed.uuid.as_simple());
    }
    for (path, why) in &run.failed {
        eprintln!("{}: {why}", path.display());
    }
    Ok(if run.failed.is_empty() { 0 } else { 1 })
}
