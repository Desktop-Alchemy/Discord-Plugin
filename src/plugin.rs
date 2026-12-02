#[cfg(windows)]
mod calls;
#[cfg(windows)]
mod credentials;
#[cfg(windows)]
mod desktop;
#[cfg(windows)]
mod dynamic;
#[cfg(windows)]
mod incoming;
#[cfg(windows)]
mod page;
#[cfg(windows)]
mod runtime;

#[cfg(windows)]
#[tokio::main(flavor = "current_thread")]
async fn main() -> anyhow::Result<()> {
    runtime::run().await
}

#[cfg(not(windows))]
fn main() {
    eprintln!("The Discord plugin requires Windows.");
    std::process::exit(1);
}
