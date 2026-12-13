//! WebVTT fixture generator: add a `wvtt` caption track to a fragmented MP4.
//!
//! Reads a single-video-track fragmented MP4 (such as ffmpeg's `-movflags cmaf+separate_moof`
//! output) and writes it to stdout with a second track carrying [`CUES`], one `wvtt` fragment per
//! cue or gap, interleaved with the video in decode order. The cues cover each kind the player
//! handles: plain text, inline styling, cue settings, a vertical cue, a REGION, a voice, and a
//! hostile payload. Gaps are `vtte` samples, as ISO/IEC 14496-30 fills them.
//!
//!   cargo run -p moq-mux --example webvtt_fixture -- video.mp4 cues.json [--loop] > out.mp4
//!
//! The cues, with their times within the loop, are written to `cues.json` for a checker to read.
//! `--loop` repeats the input forever, each pass shifted one loop later, paced in real time.
//! Without it the output is written once, as fast as possible.

use std::io::{Cursor, Write};
use std::time::Duration;

use anyhow::Context;
use mp4_atom::{DecodeMaybe, Encode};

/// The caption track's timescale: milliseconds.
const TIMESCALE: u32 = 1000;

/// The REGION every segment declares, used by the region cue.
const HEADER: &str = "WEBVTT\nKind: captions\n\nREGION\nid:speaker\nwidth:40%\nlines:2\nregionanchor:0%,100%\nviewportanchor:5%,95%\nscroll:up";

/// A caption within the loop.
struct Cue {
	start: u32,
	end: u32,
	settings: &'static str,
	payload: &'static str,
	/// The text a viewer should see, markup removed and entities decoded.
	shows: &'static str,
	/// What the checker asserts about the drawn cue.
	expect: &'static [&'static str],
}

/// The captions, in seconds within the input's loop. Times between them are gaps.
const CUES: &[Cue] = &[
	Cue {
		start: 2,
		end: 5,
		settings: "",
		payload: "Plain, <b>bold</b> and <i>italic</i>",
		shows: "Plain, bold and italic",
		expect: &["bold", "italic"],
	},
	Cue {
		start: 7,
		end: 10,
		settings: "line:10% align:start",
		payload: "Near the top",
		shows: "Near the top",
		expect: &["top"],
	},
	Cue {
		start: 12,
		end: 15,
		settings: "vertical:rl",
		payload: "Vertical",
		shows: "Vertical",
		expect: &["vertical"],
	},
	Cue {
		start: 17,
		end: 20,
		settings: "region:speaker",
		payload: "<v Alice>Alice in a region</v>",
		shows: "Alice in a region",
		expect: &["region", "voice"],
	},
	Cue {
		start: 22,
		end: 25,
		settings: "",
		payload: "&lt;img src=x onerror=alert(1)&gt;<img src=x onerror=alert(1)>",
		// The escaped tag shows as text; the real one is dropped.
		shows: "<img src=x onerror=alert(1)>",
		expect: &["inert"],
	},
];

#[tokio::main(flavor = "current_thread")]
async fn main() -> anyhow::Result<()> {
	let args: Vec<String> = std::env::args().collect();
	let usage = "usage: webvtt_fixture video.mp4 cues.json [--loop] > out.mp4";
	let input = std::fs::read(args.get(1).context(usage)?).context("reading the input MP4")?;
	let cues_path = args.get(2).context(usage)?;
	let looping = match args.get(3).map(String::as_str) {
		None => false,
		Some("--loop") => true,
		Some(other) => anyhow::bail!("unknown argument {other}; {usage}"),
	};

	let mut cursor = Cursor::new(input.as_slice());
	let mut ftyp = None;
	let mut moov = None;
	let mut fragments = Vec::new();
	while let Some(atom) = mp4_atom::Any::decode_maybe(&mut cursor).context("reading the input MP4")? {
		match atom {
			mp4_atom::Any::Ftyp(atom) => ftyp = Some(atom),
			mp4_atom::Any::Moov(atom) => moov = Some(atom),
			mp4_atom::Any::Moof(moof) => fragments.push((moof, None)),
			mp4_atom::Any::Mdat(mdat) => {
				let last = fragments.last_mut().context("mdat before any moof")?;
				anyhow::ensure!(last.1.is_none(), "two mdat after one moof");
				last.1 = Some(mdat.data);
			}
			// styp, sidx and the like say nothing the import reads.
			_ => {}
		}
	}
	let ftyp = ftyp.context("input has no ftyp")?;
	let mut moov = moov.context("input has no moov")?;
	anyhow::ensure!(moov.trak.len() == 1, "input must hold exactly one track");
	let video = &moov.trak[0];
	let video_id = video.tkhd.track_id;
	let video_scale = u64::from(video.mdia.mdhd.timescale);
	let text_id = video_id + 1;

	// The input's span decides the loop length, so each pass starts where the last one ended.
	let mut fragments: Vec<(u64, mp4_atom::Moof, Vec<u8>)> = fragments
		.into_iter()
		.map(|(moof, data)| {
			let traf = moof.traf.first().context("moof without traf")?;
			anyhow::ensure!(
				moof.traf.len() == 1 && traf.trun.len() == 1,
				"one traf and one trun per moof"
			);
			let start = traf.tfdt.as_ref().context("traf without tfdt")?.base_media_decode_time;
			Ok((start, moof, data.context("moof without mdat")?))
		})
		.collect::<anyhow::Result<_>>()?;
	fragments.sort_by_key(|(start, ..)| *start);
	let first = fragments.first().context("input has no fragments")?.0;
	let last = fragments.last().context("input has no fragments")?;
	let span = last.0 + duration(&last.1)? - first;
	// Caption passes advance by whole milliseconds, so a loop that is not one would drift under --loop.
	anyhow::ensure!(
		span * u64::from(TIMESCALE) % video_scale == 0,
		"the input's length must be a whole number of milliseconds"
	);
	let loop_ms = span * u64::from(TIMESCALE) / video_scale;
	let end = CUES.last().map_or(0, |cue| cue.end);
	anyhow::ensure!(
		u64::from(end) * 1000 <= loop_ms,
		"the input lasts {loop_ms} ms, shorter than the cues"
	);

	moov.trak.push(text_trak(video, text_id)?);
	moov.mvex
		.as_mut()
		.context("input moov has no mvex; is it fragmented?")?
		.trex
		.push(mp4_atom::Trex {
			track_id: text_id,
			default_sample_description_index: 1,
			..Default::default()
		});

	write_cues(cues_path, loop_ms)?;

	let mut out = std::io::stdout().lock();
	let mut init = Vec::new();
	ftyp.encode(&mut init)?;
	moov.encode(&mut init)?;
	out.write_all(&init)?;

	let text = text_samples(loop_ms);
	let began = kio::clock::now();
	let mut sequence = 1;
	for pass in 0u64.. {
		let mut pending = text.iter().peekable();
		for (start, moof, data) in &fragments {
			let at_ms = (start - first) * u64::from(TIMESCALE) / video_scale;
			// Each caption fragment goes out before the first video fragment at or after it.
			while let Some(sample) = pending.next_if(|sample| u64::from(sample.start) <= at_ms) {
				let decode = pass * loop_ms + u64::from(sample.start);
				write_fragment(&mut out, text_fragment(text_id, sequence, decode, sample), &sample.data)?;
				sequence += 1;
			}
			if looping {
				// Release each video fragment when its media time comes, so a viewer joins a live stream.
				// The caption fragments written above go out with the previous one, about a fragment early.
				out.flush()?;
				kio::clock::sleep_until(began.saturating_add(Duration::from_millis(pass * loop_ms + at_ms))).await;
			}
			let mut moof = moof.clone();
			moof.mfhd.sequence_number = sequence;
			sequence += 1;
			if let Some(tfdt) = moof.traf[0].tfdt.as_mut() {
				tfdt.base_media_decode_time = start - first + pass * span;
			}
			write_fragment(&mut out, moof, data)?;
		}
		for sample in pending {
			let decode = pass * loop_ms + u64::from(sample.start);
			write_fragment(&mut out, text_fragment(text_id, sequence, decode, sample), &sample.data)?;
			sequence += 1;
		}
		if !looping {
			break;
		}
	}
	out.flush()?;
	Ok(())
}

/// The fragment's duration in its track's timescale, from its trun or its tfhd default.
fn duration(moof: &mp4_atom::Moof) -> anyhow::Result<u64> {
	let traf = &moof.traf[0];
	let default = traf.tfhd.default_sample_duration;
	traf.trun[0]
		.samples
		.iter()
		.map(|entry| {
			entry
				.duration
				.or(default)
				.map(u64::from)
				.context("sample without a duration")
		})
		.sum()
}

/// The caption trak: the video's, re-labelled as text with one `wvtt` sample entry.
fn text_trak(video: &mp4_atom::Trak, track_id: u32) -> anyhow::Result<mp4_atom::Trak> {
	let mut trak = video.clone();
	trak.tkhd.track_id = track_id;
	trak.tkhd.width = Default::default();
	trak.tkhd.height = Default::default();
	trak.edts = None;
	trak.mdia.mdhd.timescale = TIMESCALE;
	trak.mdia.mdhd.duration = 0;
	trak.mdia.mdhd.language = "eng".into();
	trak.mdia.hdlr.handler = b"text".into();
	trak.mdia.hdlr.name = "English".into();
	trak.mdia.minf.vmhd = None;
	trak.mdia.minf.nmhd = Some(mp4_atom::Nmhd {});
	trak.mdia.minf.stbl.stsd.codecs = vec![mp4_atom::Codec::Wvtt(mp4_atom::Wvtt {
		plaintext: mp4_atom::PlainText {
			data_reference_index: 1,
		},
		config: mp4_atom::VttC { config: HEADER.into() },
		label: None,
		btrt: None,
	})];
	trak.mdia.minf.stbl.stss = None;
	trak.mdia.minf.stbl.ctts = None;
	Ok(trak)
}

/// One caption sample: a cue, or the empty gap before the next one.
struct Sample {
	start: u32,
	duration: u32,
	data: Vec<u8>,
}

/// The caption track's samples over one loop, in milliseconds, with no gaps in decode time.
fn text_samples(loop_ms: u64) -> Vec<Sample> {
	let mut samples = Vec::new();
	let mut at = 0;
	let gap = |start: u32, end: u32| Sample {
		start,
		duration: end - start,
		data: atom(b"vtte", &[]),
	};
	for cue in CUES {
		let (start, end) = (cue.start * 1000, cue.end * 1000);
		if start > at {
			samples.push(gap(at, start));
		}
		let mut body = Vec::new();
		if !cue.settings.is_empty() {
			body.extend(atom(b"sttg", cue.settings.as_bytes()));
		}
		body.extend(atom(b"payl", cue.payload.as_bytes()));
		samples.push(Sample {
			start,
			duration: end - start,
			data: atom(b"vttc", &body),
		});
		at = end;
	}
	let loop_ms = u32::try_from(loop_ms).expect("a loop shorter than 49 days");
	if loop_ms > at {
		samples.push(gap(at, loop_ms));
	}
	samples
}

fn text_fragment(track_id: u32, sequence: u32, decode: u64, sample: &Sample) -> mp4_atom::Moof {
	mp4_atom::Moof {
		mfhd: mp4_atom::Mfhd {
			sequence_number: sequence,
		},
		traf: vec![mp4_atom::Traf {
			tfhd: mp4_atom::Tfhd {
				track_id,
				default_base_is_moof: true,
				..Default::default()
			},
			tfdt: Some(mp4_atom::Tfdt {
				base_media_decode_time: decode,
			}),
			trun: vec![mp4_atom::Trun {
				data_offset: Some(0),
				samples: vec![mp4_atom::TrunEntry {
					duration: Some(sample.duration),
					size: Some(sample.data.len() as u32),
					flags: Some(0x0200_0000),
					cts: None,
				}]
				.into(),
			}],
			..Default::default()
		}],
	}
}

/// Write a moof and its mdat, pointing the trun at the mdat's payload.
fn write_fragment(out: &mut impl Write, mut moof: mp4_atom::Moof, data: &[u8]) -> anyhow::Result<()> {
	let mut encoded = Vec::new();
	moof.encode(&mut encoded)?;
	// The data offset counts from the moof's first byte to the payload, past the mdat header.
	moof.traf[0].trun[0].data_offset = Some(i32::try_from(encoded.len() + 8)?);
	encoded.clear();
	moof.encode(&mut encoded)?;
	mp4_atom::Mdat { data: data.to_vec() }.encode(&mut encoded)?;
	out.write_all(&encoded)?;
	Ok(())
}

fn atom(kind: &[u8; 4], body: &[u8]) -> Vec<u8> {
	let mut out = Vec::with_capacity(8 + body.len());
	out.extend_from_slice(&u32::try_from(8 + body.len()).expect("small box").to_be_bytes());
	out.extend_from_slice(kind);
	out.extend_from_slice(body);
	out
}

fn write_cues(path: &str, loop_ms: u64) -> anyhow::Result<()> {
	let cues: Vec<_> = CUES
		.iter()
		.map(|cue| {
			serde_json::json!({
				"start": cue.start,
				"end": cue.end,
				"shows": cue.shows,
				"expect": cue.expect,
			})
		})
		.collect();
	let json = serde_json::json!({ "loop": loop_ms as f64 / 1000.0, "cues": cues });
	std::fs::write(path, serde_json::to_vec_pretty(&json)?).context("writing the cue list")?;
	Ok(())
}
