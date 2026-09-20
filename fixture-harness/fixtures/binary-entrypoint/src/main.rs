use std::process::ExitCode;

fn main() -> ExitCode {
    if std::env::args().nth(1).as_deref() == Some("accept") {
        println!("accepted");
        ExitCode::SUCCESS
    } else {
        eprintln!("refused");
        ExitCode::from(7)
    }
}
