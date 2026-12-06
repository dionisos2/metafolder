use super::*;

// ── Moving records to another repository (doc "Moving records to another repository") ──

/// What `mf move` is asked.
pub struct MoveArgs<'a> {
    pub to: &'a str,
    pub path: Option<&'a str>,
    pub force: bool,
    pub unlink: bool,
    pub query: &'a str,
    pub simplified: bool,
}

/// `mf move --to REPO QUERY` — the records the query selects, and their files,
/// from the selected repository to `REPO` (`core::moving`).
pub fn move_records(ctx: &Ctx, args: &MoveArgs) -> Result<i32, CliError> {
    let base = ctx.repo_base()?;
    let source = Uuid::parse_str(base.trim_start_matches("/repos/"))
        .map_err(|_| CliError::Op(format!("invalid repository prefix {base}")))?;
    let target = match Uuid::parse_str(args.to) {
        Ok(u) => u,
        Err(_) => {
            let repos = ctx.client.get("/repos", &[])?;
            metafolder_core::daemon_client::repo_uuid_by_name(&repos, args.to)
                .map_err(CliError::Op)?
        }
    };
    let predicate =
        if args.simplified { expand_simplified(args.query)? } else { args.query.to_string() };
    let req = metafolder_core::moving::MoveRequest {
        source,
        target,
        query: parse_dsl(&predicate)?,
        dest: args.path.map(metafolder_core::metarecord::TreePath::from),
        force: args.force,
        unlink: args.unlink,
    };
    let report = metafolder_core::moving::move_records(&ctx.client, &req)
        .map_err(|e| CliError::Op(e.to_string().trim_end().to_string()))?;
    for item in &report.moved {
        println!("moved {item}");
    }
    for warning in &report.warnings {
        eprintln!("warning: {warning}");
    }
    println!("{} item(s), {} record(s) moved", report.moved.len(), report.records);
    match &report.stopped {
        None => Ok(0),
        Some((item, why)) => {
            eprintln!("stopped at {item}: {why}");
            eprintln!(
                "left in the source ({}), run the same command to finish:",
                report.left.len()
            );
            for left in &report.left {
                eprintln!("  {left}");
            }
            Ok(1)
        }
    }
}
