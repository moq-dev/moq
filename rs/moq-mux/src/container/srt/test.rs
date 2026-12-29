use super::*;
use moq_net::Timestamp;

fn ms(value: u64) -> Timestamp {
	Timestamp::from_millis(value).unwrap()
}

#[test]
fn cues_convert_to_subrip() {
	let mut output = String::new();
	let mut cue = Cue::new(
		ms(3_723_004),
		ms(3_724_000),
		"<v Speaker 1><b.loud>a &amp; b</b> &lt;3 &#x263A;\n\n<00:00:01.000><c>c</c> & d",
	);
	cue.settings = "align:start".into();
	write(&mut output, 2, &cue).unwrap();
	assert_eq!(
		output,
		"2\n01:02:03,004 --> 01:02:04,000\n<b>a & b</b> <3 \u{263a}\nc & d\n\n"
	);
}
