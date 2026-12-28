use super::*;

fn video(uri: usize, codec: &str) -> VideoVariant {
	VideoVariant::new("v".repeat(uri), u64::MAX, codec).with_resolution(Some(u32::MAX), Some(u32::MAX))
}

fn audio(uri: usize, codec: String) -> AudioVariant {
	AudioVariant::new("audio", "a".repeat(uri), 1, codec)
}

fn count(out: &str, tag: &str) -> usize {
	out.lines().filter(|line| line.starts_with(tag)).count()
}

/// Long names under many audio codecs are listed only as far as a master's limit goes.
#[test]
fn a_video_is_listed_under_every_audio_codec_or_not_at_all() {
	let videos: Vec<_> = (0..128).map(|_| video(6_900, "avc1.42c01f")).collect();
	let audios: Vec<_> = (0..124).map(|at| audio(10, format!("mp4a.40.{at}"))).collect();
	let out = render(Playlist::new(&videos, &audios));
	assert!(out.len() <= limit::MASTER, "{}", out.len());
	assert_eq!(count(&out, "#EXT-X-MEDIA:"), 124);
	let listed = count(&out, "#EXT-X-STREAM-INF:");
	assert!(listed > 0 && listed < 128 * 124, "{listed}");
	assert_eq!(listed % 124, 0, "{listed}");
	// It left out no more than it had to.
	assert!(out.len() > limit::MASTER - 124 * 7_100, "{}", out.len());
}

#[test]
fn a_master_is_full_to_the_byte() {
	// What the entry of an empty URI takes from the room, and the header before it.
	let entry = TAG + "vp8".len();
	let room = limit::MASTER - render(Playlist::default()).len();
	let fits = render(Playlist::new(&[video(room - entry, "vp8")], &[]));
	assert_eq!(count(&fits, "#EXT-X-STREAM-INF:"), 1);
	assert!(fits.len() <= limit::MASTER);
	let over = render(Playlist::new(&[video(room - entry + 1, "vp8"), video(1, "vp9")], &[]));
	assert_eq!(count(&over, "#EXT-X-STREAM-INF:"), 1, "the shorter one is still listed");
	assert!(over.contains("vp9"));
}

#[test]
fn audio_leaves_half_for_the_variants() {
	let audios: Vec<_> = (0..20).map(|_| audio(limit::MASTER / 16, "opus".into())).collect();
	let out = render(Playlist::new(&[video(10, "vp8")], &audios));
	assert!(out.len() <= limit::MASTER / 2 + 1_000, "{}", out.len());
	assert_eq!(count(&out, "#EXT-X-MEDIA:"), 7);
	assert_eq!(count(&out, "#EXT-X-STREAM-INF:"), 1);
	// Every variant names a group that exists.
	assert!(out.contains(",AUDIO=\"aud\"\n"));
}

#[test]
fn an_audio_codec_left_out_leaves_no_group() {
	let out = render(Playlist::new(
		&[video(10, "vp8")],
		&[audio(10, "opus".into()), audio(limit::MASTER / 2, "mp4a.40.2".into())],
	));
	assert_eq!(count(&out, "#EXT-X-STREAM-INF:"), 1);
	assert!(out.contains("CODECS=\"vp8,opus\",AUDIO=\"aud\"\n"));
	assert!(!out.contains("mp4a"));
}

#[test]
fn an_oversized_audio_does_not_reserve_its_name() {
	let out = render(Playlist::new(
		&[],
		&[audio(limit::MASTER, "opus".into()), audio(10, "opus".into())],
	));
	assert!(out.contains(r#"NAME="audio","#));
	assert!(!out.contains(r#"NAME="audio~","#));
}
