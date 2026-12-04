fn main() -> anyhow::Result<()> {
    let args: Vec<std::ffi::OsString> = std::env::args_os().skip(1).collect();
    if let Some(result) = acp_local_ide::management::run_if_requested(&args) {
        return result;
    }
    if args.is_empty() || args.as_slice() == ["--help"] {
        println!("{}", acp_local_ide::management::USAGE);
        return Ok(());
    }
    anyhow::bail!("{}", acp_local_ide::management::USAGE)
}
