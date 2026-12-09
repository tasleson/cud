//! A thin binary around the helper, so the integration tests have something to start.

fn main() {
    if let Some(source) = codeforme_sandbox::helper_source(std::env::args_os().skip(1)) {
        std::process::exit(codeforme_sandbox::helper_main(source));
    }
    eprintln!(
        "usage: codeforme-sandbox {} < request (an internal tool of codeforme)",
        codeforme_sandbox::HELPER_ARG
    );
    std::process::exit(2);
}
