//! A thin binary around the helper, so the integration tests have something to start.

fn main() {
    let mut args = std::env::args_os().skip(1);
    let source = args
        .next()
        .and_then(|a| codeforme_sandbox::helper_source(&a));
    if let Some(source) = source
        && args.next().is_none()
    {
        std::process::exit(codeforme_sandbox::helper_main(source));
    }
    eprintln!(
        "usage: codeforme-sandbox {} < request (an internal tool of codeforme)",
        codeforme_sandbox::HELPER_ARG
    );
    std::process::exit(2);
}
