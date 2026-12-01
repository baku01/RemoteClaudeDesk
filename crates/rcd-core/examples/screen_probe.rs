//! Reads this computer's screen the way a session would, without acting on it:
//! `cargo run -p rcd-core --example screen_probe -- [window] [query] [--shot]`.
//! Needs the Accessibility (and, for `--shot`, Screen Recording) permission on macOS.

use std::sync::atomic::AtomicBool;
use std::sync::Arc;

use rcd_core::protocol::Op;
use rcd_core::screen::Screen;

#[tokio::main]
async fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let shot = args.iter().any(|a| a == "--shot");
    let mut words = args.into_iter().filter(|a| a != "--shot");
    let (window, query) = (words.next(), words.next());
    let screen = Screen::start(Arc::new(AtomicBool::new(true)));

    let started = std::time::Instant::now();
    let state = screen.run(Op::ScreenState { window, query }).await;
    println!("ok={} in {:?}\n{}", state.ok, started.elapsed(), state.output);
    println!("~{} tokens of text", state.output.len() / 4);

    if shot {
        let started = std::time::Instant::now();
        let shot = screen.run(Op::Screenshot { region: None }).await;
        let size = shot.image.as_ref().and_then(|i| i.bytes()).map_or(0, |b| b.len());
        println!("\nok={} in {:?}: {} ({size} bytes of PNG)", shot.ok, started.elapsed(), shot.output);
    }
}
