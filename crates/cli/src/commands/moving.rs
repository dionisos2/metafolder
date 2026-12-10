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

// ── Copying a metarecord onto a new file (doc "Copying a metarecord") ──

/// `mf metarecord -i UUID copy --file FILE --to PATH` — `FILE` put at `PATH`
/// with a copy of the record's fields (`core::copying`); prints the new uuid.
pub fn copy_record(ctx: &Ctx, uuid: &str, file: &Path, to: &Path) -> Result<i32, CliError> {
    let source = Uuid::parse_str(uuid)
        .map_err(|_| CliError::Usage(format!("invalid metarecord UUID: '{uuid}'")))?;
    let info = ctx.repo_info()?;
    let root = info["root"]
        .as_str()
        .ok_or_else(|| CliError::Op("daemon did not report the repo root".into()))?;
    let root = metafolder_core::fsentry::canonical(Path::new(root))
        .map_err(|e| CliError::Op(format!("{root}: {e}")))?;
    // The target does not exist yet: its directory is resolved, its name kept.
    let (Some(dir), Some(name)) = (to.parent(), to.file_name()) else {
        return Err(CliError::Usage(format!("{} names no file", to.display())));
    };
    let dir = if dir.as_os_str().is_empty() { Path::new(".") } else { dir };
    let dir = metafolder_core::fsentry::canonical(dir)
        .map_err(|e| CliError::Op(format!("{}: {e}", dir.display())))?;
    let dest = repo_path(&root, &dir.join(name))?;
    let req = metafolder_core::copying::CopyRequest {
        repo: Uuid::parse_str(&repo_id(ctx)?)
            .map_err(|_| CliError::Op("the daemon named an invalid repository".into()))?,
        source,
        file: file.to_path_buf(),
        dest,
        set: Vec::new(),
        unset: Vec::new(),
    };
    let report = metafolder_core::copying::copy_record(&ctx.client, &req).map_err(CliError::Op)?;
    for warning in &report.warnings {
        eprintln!("warning: {warning}");
    }
    println!("{}", report.uuid.as_simple());
    Ok(0)
}
