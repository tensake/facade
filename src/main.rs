use facade::App;

fn main() {
    tracing_subscriber::fmt()
        .with_timer(tracing_subscriber::fmt::time::ChronoLocal::new(
            "%Y-%m-%d %H:%M:%S".to_string(),
        ))
        .with_max_level(tracing::Level::DEBUG)
        .init();

    let app = App::new();
    app.run();
}
