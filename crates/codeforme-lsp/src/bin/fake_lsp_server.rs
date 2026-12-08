//! A scripted language server on standard input and output, for the tests. Its behaviour
//! comes from the JSON in `FAKE_LSP_OPTIONS`; see `codeforme_lsp::fake::Options`.

#[tokio::main]
async fn main() {
    let options = std::env::var("FAKE_LSP_OPTIONS")
        .ok()
        .and_then(|v| serde_json::from_str(&v).ok())
        .unwrap_or_default();
    codeforme_lsp::fake::serve(options, tokio::io::stdin(), tokio::io::stdout(), |line| {
        eprintln!("{line}")
    })
    .await;
}
