//! Hosts one CLAP or VST3 plugin for a `moq_audio::filter::Chain`, over stdin and stdout.

fn main() -> std::process::ExitCode {
	match moq_audio::filter::plugin::serve() {
		Ok(()) => std::process::ExitCode::SUCCESS,
		Err(error) => {
			eprintln!("{error}");
			std::process::ExitCode::FAILURE
		}
	}
}
