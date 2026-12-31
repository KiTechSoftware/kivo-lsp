mod protocol;
mod recovery;
mod server;

fn main() {
    match protocol::run(std::io::stdin().lock(), std::io::stdout().lock()) {
        Ok(true) => {}
        Ok(false) => std::process::exit(1),
        Err(error) => {
            eprintln!("kivo-lsp: {error}");
            std::process::exit(1);
        }
    }
}
