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
    let outcome = metafolder_core::reencode::reencode(file, out, target, try_card, &mut report)
        .map_err(CliError::Op)?;
    if let Some(why) = &outcome.card_failure {
        eprintln!("the graphics card could not encode it, the processor did: {why}");
    }
    let by = if outcome.by_card { "the graphics card" } else { "the processor" };
    eprintln!("{} ({}, by {by})", out.display(), target.codec.name());
    Ok(0)
}
