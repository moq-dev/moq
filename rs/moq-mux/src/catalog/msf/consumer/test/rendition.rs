use super::*;

#[test]
fn invalid_rendition_rejects_the_whole_catalog() {
	let video = video_track("video", moq_msf::Packaging::Loc, None);
	let audio = audio_track("audio", moq_msf::Packaging::Loc);
	let catalog = moq_msf::Catalog::<()>::new(vec![video, audio]);
	for (index, field, value) in [
		(0, "width", serde_json::json!(0)),
		(0, "height", serde_json::json!(0)),
		(1, "samplerate", serde_json::json!(0)),
		(1, "channelConfig", serde_json::json!("0")),
	] {
		let mut json = serde_json::to_value(&catalog).unwrap();
		json["tracks"][index][field] = value;
		let msf = moq_msf::Catalog::<()>::from_str(&json.to_string()).unwrap();
		assert!(from_msf(&msf, &moq_net::Path::empty()).is_err(), "{field}");
	}
	let mut json = serde_json::to_value(&catalog).unwrap();
	json["tracks"][0]["framerate"] = serde_json::json!(-1);
	assert!(
		moq_msf::Catalog::<()>::from_str(&json.to_string()).is_err(),
		"framerate"
	);
}

#[test]
fn zero_framerate_is_no_hint() {
	let mut video = video_track("video", moq_msf::Packaging::Loc, None);
	video.framerate = Some(0.0);
	let msf = moq_msf::Catalog::<()>::new(vec![video]);
	let catalog = from_msf(&msf, &moq_net::Path::empty()).unwrap();
	assert_eq!(catalog.video.renditions["video"].framerate, None);
}
