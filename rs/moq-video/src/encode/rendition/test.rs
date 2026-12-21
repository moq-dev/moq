use super::*;
use crate::Size;

/// A rendition takes a fraction strictly between nothing and the whole picture, under a name
/// that is one track segment.
#[test]
fn a_rendition_refuses_what_it_cannot_publish() {
	for (name, scale) in [
		("sd", 0.0),
		("sd", 1.0),
		("sd", -0.5),
		("sd", f64::NAN),
		("", 0.5),
		("a/b", 0.5),
	] {
		assert!(Rendition::new(name, scale).is_err(), "{name:?} at {scale}");
	}
	let parsed: Rendition = "sd=0.25".parse().unwrap();
	assert_eq!(parsed, Rendition::new("sd", 0.25).unwrap());
	assert_eq!(parsed.track(), "video/sd");
	for arg in ["sd", "sd=", "sd=quarter", "=0.25", "sd=2"] {
		assert!(arg.parse::<Rendition>().is_err(), "{arg}");
	}
}

/// A scale is a fraction of the pixels, so each side takes its square root, rounded down to
/// even, and a source too small to scale is refused rather than encoded at nothing.
#[test]
fn a_rendition_scales_its_pixels() {
	let quarter = Rendition::new("sd", 0.25).unwrap();
	assert_eq!(quarter.size(Size::new(1920, 1080)).unwrap(), Size::new(960, 540));
	assert_eq!(quarter.size(Size::new(1279, 721)).unwrap(), Size::new(638, 360));
	let half = Rendition::new("hd", 0.5).unwrap();
	assert_eq!(half.size(Size::new(1920, 1080)).unwrap(), Size::new(1356, 762));
	assert!(Rendition::new("tiny", 0.01).unwrap().size(Size::new(10, 10)).is_err());
}
