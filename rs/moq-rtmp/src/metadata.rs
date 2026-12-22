use kodecs_rtmp::amf0::{Amf0Value, Values};
use kodecs_rtmp::sessions::StreamMetadata;

/// The rates an `onMetaData` states, all the FLV importer reads: it takes the rest from the sequence
/// headers.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Rates {
	framerate: Option<f64>,
	/// Kilobits per second.
	video: Option<f64>,
	/// Kilobits per second.
	audio: Option<f64>,
}

impl Rates {
	/// Keep the rates a stream can have, or `None` when that is none of them.
	fn new(framerate: Option<f64>, video: Option<f64>, audio: Option<f64>) -> Option<Self> {
		let [framerate, video, audio] =
			[framerate, video, audio].map(|rate| rate.filter(|rate| rate.is_finite() && *rate > 0.0));
		(framerate.or(video).or(audio).is_some()).then_some(Self {
			framerate,
			video,
			audio,
		})
	}

	/// The rates of a description the client session read, which rounds the bitrates down to whole
	/// kilobits and saturates one too large.
	pub(crate) fn of(metadata: &StreamMetadata) -> Option<Self> {
		let bitrate = |kbps: Option<u32>| kbps.filter(|kbps| *kbps < u32::MAX).map(f64::from);
		Self::new(
			metadata.video_frame_rate.map(f64::from),
			bitrate(metadata.video_bitrate_kbps),
			bitrate(metadata.audio_bitrate_kbps),
		)
	}

	/// The FLV script tag body stating them.
	pub(crate) fn script(self) -> Vec<u8> {
		let rates = [
			("framerate", self.framerate),
			("videodatarate", self.video),
			("audiodatarate", self.audio),
		];
		let rates = rates
			.into_iter()
			.filter_map(|(name, rate)| Some((name.to_string(), Amf0Value::Number(rate?))))
			.collect();
		let values = vec![Amf0Value::Utf8String("onMetaData".into()), Amf0Value::Object(rates)];
		kodecs_rtmp::amf0::serialize(&values).expect("three short properties serialize")
	}
}

/// Read a data message's `onMetaData`, with or without the `@setDataFrame` a publisher leads with, or
/// `None` for any other script data and one stating no rate.
pub(crate) fn parse(data: &[u8]) -> Option<Rates> {
	let mut values = Values::decode(data).ok()?;
	let mut name = values.next()?.get_string()?;
	if name == "@setDataFrame" {
		name = values.next()?.get_string()?;
	}
	if name != "onMetaData" {
		return None;
	}
	let (mut framerate, mut video, mut audio) = (None, None, None);
	for (name, value) in values.next()?.get_object_properties()? {
		let rate = match name {
			"framerate" => &mut framerate,
			"videodatarate" => &mut video,
			"audiodatarate" => &mut audio,
			_ => continue,
		};
		*rate = value.get_number().or(*rate);
	}
	Rates::new(framerate, video, audio)
}

/// Counts the script data one RTMP source discards, warning once and summarizing on drop.
#[derive(Default)]
pub(crate) struct Dropped {
	pub(crate) count: u64,
	/// The broadcast path, logged in place of the credential-bearing stream key.
	path: String,
}

impl Dropped {
	pub(crate) fn new(path: &str) -> Self {
		Self {
			count: 0,
			path: path.to_string(),
		}
	}

	pub(crate) fn record(&mut self) {
		self.count += 1;
		if self.count == 1 {
			tracing::warn!(path = %self.path, count = self.count, "discarding RTMP stream metadata");
		}
	}
}

impl Drop for Dropped {
	fn drop(&mut self) {
		if self.count > 1 {
			tracing::warn!(path = %self.path, count = self.count, "RTMP metadata discard summary");
		}
	}
}

/// An `onCuePoint` AMF0 data message on stream 1, as an encoder serializes it.
#[cfg(test)]
pub(crate) fn cue_point_packet() -> Vec<u8> {
	let message = kodecs_rtmp::messages::RtmpMessage::Amf0Data {
		values: vec![
			Amf0Value::Utf8String("onCuePoint".into()),
			Amf0Value::Object([("name".to_string(), Amf0Value::Utf8String("ad".into()))].into()),
		],
	};
	let payload = message
		.into_message_payload(kodecs_rtmp::time::RtmpTimestamp::new(0), 1)
		.unwrap();
	let mut serializer = kodecs_rtmp::chunk_io::ChunkSerializer::new();
	serializer.serialize(&payload, false, false).unwrap().bytes
}

#[cfg(test)]
mod test;
