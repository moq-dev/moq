use super::{Name, Names};

#[test]
fn a_name_keeps_its_number_until_forgotten() {
	let mut names = Names::default();
	let first = names.intern("b");
	let second = names.intern("a");
	assert!(
		Name::default() < first && first < second,
		"in the order they were numbered"
	);
	assert_eq!(names.intern("b"), first);
	names.retain(|name| *name == second);
	assert!(names.get("b").is_none());
	assert_eq!(names.get("a"), Some(&second));
	assert!(names.intern("b") > second, "a returning name is a new one");
	assert_eq!(&*first, "b");
}
