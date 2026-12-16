//! A thin binary around the helper, so the integration tests have something to start.

fn main() {
    if let Some(source) = cud_sandbox::helper_source(std::env::args_os().skip(1)) {
        std::process::exit(cud_sandbox::helper_main(source));
    }
    eprintln!(
        "usage: cud-sandbox {} < request (an internal tool of cud)",
        cud_sandbox::HELPER_ARG
    );
    std::process::exit(2);
}
