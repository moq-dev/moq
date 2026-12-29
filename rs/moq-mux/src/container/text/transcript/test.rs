use super::*;

#[test]
fn revisions_are_validated() {
	let revision = Revision::parse(
		br#"{"id":41,"final":true,"start":12.48,"end":12.70,"lang":"en","speaker":0,"text":"like <a>","words":[]}"#,
	)
	.unwrap();
	assert!(revision.done);
	assert_eq!(revision.cue_text(), "<v Speaker 1>like &lt;a&gt;");
	assert_eq!(revision.duration_micros(), 220_000);

	let entity = br#"{"id":1,"final":true,"start":0,"end":1,"text":"a","words":[{}],"entities":[{"words":{"start":0,"end":1}}]}"#;
	assert!(Revision::parse(entity).is_ok());

	for bad in [
		br#"{"id":1,"final":true,"start":2,"end":1,"text":""}"#.as_slice(),
		br#"{"id":1,"final":true,"start":-1,"end":1,"text":""}"#,
		br#"{"id":-1,"final":true,"start":0,"end":1,"text":""}"#,
		br#"{"id":1,"start":0,"end":1,"text":""}"#,
		br#"{"id":1,"final":true,"start":0,"end":1,"text":"a","entities":[]}"#,
		br#"{"id":1,"final":false,"start":0,"end":1,"text":"a","words":[{}],"entities":[]}"#,
		br#"{"id":1,"final":true,"start":0,"end":1,"text":"a","words":[{}],"entities":[{"words":{"start":0,"end":2}}]}"#,
		br#"{"id":1,"final":true,"start":0,"end":1,"text":"a","words":[{}],"entities":[{"words":{"start":0,"end":0}}]}"#,
		b"not json",
	] {
		assert!(Revision::parse(bad).is_err());
	}
}
