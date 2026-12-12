use super::*;

// Test table from draft-ietf-moq-transport-14 Section 10.4.2 Table 7
#[test]
fn test_group_flags_spec_table() {
	// Type 0x10: No subgroup field, Subgroup ID = 0, No extensions, No end
	let flags = GroupFlags::decode(0x10).unwrap();
	assert!(!flags.has_subgroup);
	assert!(!flags.has_subgroup_object);
	assert!(!flags.has_extensions);
	assert!(!flags.has_end);
	assert!(flags.has_priority);
	assert_eq!(flags.encode().unwrap(), 0x10);

	// Type 0x11: No subgroup field, Subgroup ID = 0, Extensions, No end
	let flags = GroupFlags::decode(0x11).unwrap();
	assert!(!flags.has_subgroup);
	assert!(!flags.has_subgroup_object);
	assert!(flags.has_extensions);
	assert!(!flags.has_end);
	assert_eq!(flags.encode().unwrap(), 0x11);

	// Type 0x12: No subgroup field, Subgroup ID = First Object ID, No extensions, No end
	let flags = GroupFlags::decode(0x12).unwrap();
	assert!(!flags.has_subgroup);
	assert!(flags.has_subgroup_object);
	assert!(!flags.has_extensions);
	assert!(!flags.has_end);
	assert_eq!(flags.encode().unwrap(), 0x12);

	// Type 0x13: No subgroup field, Subgroup ID = First Object ID, Extensions, No end
	let flags = GroupFlags::decode(0x13).unwrap();
	assert!(!flags.has_subgroup);
	assert!(flags.has_subgroup_object);
	assert!(flags.has_extensions);
	assert!(!flags.has_end);
	assert_eq!(flags.encode().unwrap(), 0x13);

	// Type 0x14: Subgroup field present, No extensions, No end
	let flags = GroupFlags::decode(0x14).unwrap();
	assert!(flags.has_subgroup);
	assert!(!flags.has_subgroup_object);
	assert!(!flags.has_extensions);
	assert!(!flags.has_end);
	assert_eq!(flags.encode().unwrap(), 0x14);

	// Type 0x15: Subgroup field present, Extensions, No end
	let flags = GroupFlags::decode(0x15).unwrap();
	assert!(flags.has_subgroup);
	assert!(!flags.has_subgroup_object);
	assert!(flags.has_extensions);
	assert!(!flags.has_end);
	assert_eq!(flags.encode().unwrap(), 0x15);

	// Type 0x18: No subgroup field, Subgroup ID = 0, No extensions, End of group
	let flags = GroupFlags::decode(0x18).unwrap();
	assert!(!flags.has_subgroup);
	assert!(!flags.has_subgroup_object);
	assert!(!flags.has_extensions);
	assert!(flags.has_end);
	assert_eq!(flags.encode().unwrap(), 0x18);

	// Type 0x19: No subgroup field, Subgroup ID = 0, Extensions, End of group
	let flags = GroupFlags::decode(0x19).unwrap();
	assert!(!flags.has_subgroup);
	assert!(!flags.has_subgroup_object);
	assert!(flags.has_extensions);
	assert!(flags.has_end);
	assert_eq!(flags.encode().unwrap(), 0x19);

	// Type 0x1A: No subgroup field, Subgroup ID = First Object ID, No extensions, End of group
	let flags = GroupFlags::decode(0x1A).unwrap();
	assert!(!flags.has_subgroup);
	assert!(flags.has_subgroup_object);
	assert!(!flags.has_extensions);
	assert!(flags.has_end);
	assert_eq!(flags.encode().unwrap(), 0x1A);

	// Type 0x1B: No subgroup field, Subgroup ID = First Object ID, Extensions, End of group
	let flags = GroupFlags::decode(0x1B).unwrap();
	assert!(!flags.has_subgroup);
	assert!(flags.has_subgroup_object);
	assert!(flags.has_extensions);
	assert!(flags.has_end);
	assert_eq!(flags.encode().unwrap(), 0x1B);

	// Type 0x1C: Subgroup field present, No extensions, End of group
	let flags = GroupFlags::decode(0x1C).unwrap();
	assert!(flags.has_subgroup);
	assert!(!flags.has_subgroup_object);
	assert!(!flags.has_extensions);
	assert!(flags.has_end);
	assert_eq!(flags.encode().unwrap(), 0x1C);

	// Type 0x1D: Subgroup field present, Extensions, End of group
	let flags = GroupFlags::decode(0x1D).unwrap();
	assert!(flags.has_subgroup);
	assert!(!flags.has_subgroup_object);
	assert!(flags.has_extensions);
	assert!(flags.has_end);
	assert_eq!(flags.encode().unwrap(), 0x1D);

	// Invalid: Both has_subgroup and has_subgroup_object (would be 0x16)
	assert!(GroupFlags::decode(0x16).is_err());
}

#[test]
fn test_group_flags_no_priority_range() {
	// v15: 0x30 range = same flags as 0x10 range but no priority
	let flags = GroupFlags::decode(0x30).unwrap();
	assert!(!flags.has_priority);
	assert!(!flags.has_subgroup);
	assert!(!flags.has_extensions);
	assert!(!flags.has_end);
	assert_eq!(flags.encode().unwrap(), 0x30);

	let flags = GroupFlags::decode(0x38).unwrap();
	assert!(!flags.has_priority);
	assert!(flags.has_end);
	assert_eq!(flags.encode().unwrap(), 0x38);

	let flags = GroupFlags::decode(0x3D).unwrap();
	assert!(!flags.has_priority);
	assert!(flags.has_subgroup);
	assert!(flags.has_extensions);
	assert!(flags.has_end);
	assert_eq!(flags.encode().unwrap(), 0x3D);

	// Invalid: Both has_subgroup and has_subgroup_object in no-priority range
	assert!(GroupFlags::decode(0x36).is_err());
}

/// FIRST_OBJECT says the stream carries the subgroup from its first published object.
/// It is the only signal that a group arrived with its head missing, so the value has
/// to survive decode rather than being stripped with the bit.
#[test]
fn first_object_round_trips() {
	for version in [Version::Draft18, Version::Draft20, Version::Draft22, Version::Draft23] {
		for first_object in [true, false] {
			let flags = GroupFlags {
				first_object,
				..Default::default()
			};
			let encoded = flags.encode().unwrap();
			assert_eq!(
				(encoded & GroupFlags::FIRST_OBJECT_BIT) != 0,
				first_object,
				"{version} {first_object}"
			);
			assert_eq!(GroupFlags::decode(encoded).unwrap().first_object, first_object);
		}
	}
}

/// Draft-18 byte 0x70..=0x7D should decode to the same flags as 0x30..=0x3D.
#[test]
fn test_draft18_extended_range() {
	// 0x70 = 0x30 (no-priority, no flags) + 0x40 (FIRST_OBJECT)
	let flags = GroupFlags::decode(0x70).unwrap();
	assert!(!flags.has_priority);
	assert!(!flags.has_subgroup);
	assert!(!flags.has_extensions);
	assert!(!flags.has_end);

	// 0x7D = 0x3D + 0x40
	let flags = GroupFlags::decode(0x7D).unwrap();
	assert!(!flags.has_priority);
	assert!(flags.has_subgroup);
	assert!(flags.has_extensions);
	assert!(flags.has_end);
}

/// Regression: a publisher-emitted Draft18 GroupHeader byte must match the
/// SUBGROUP_HEADER form `(byte & 0x90) == 0x10` and decode as flags, which is how
/// the uni-stream classifier recognizes it. Otherwise the uni stream is an unknown
/// type, which closes the session.
#[test]
fn test_draft18_group_header_passes_stream_classifier() {
	let header = GroupHeader {
		track_alias: 1,
		group_id: 0,
		sub_group_id: 0,
		publisher_priority: 0,
		flags: GroupFlags::default(),
	};

	let mut buf = Vec::new();
	header
		.encode(&mut Encoder::new(&mut buf, Version::Draft18.into()), Version::Draft18)
		.unwrap();
	let type_byte = buf[0] as u64;

	assert_eq!(
		type_byte & 0x90,
		0x10,
		"draft-18 SUBGROUP_HEADER type 0x{type_byte:02x} is outside the SUBGROUP_HEADER form",
	);
	// The check in session.rs::UniType::classify.
	assert!(
		GroupFlags::decode(type_byte).is_ok(),
		"draft-18 SUBGROUP_HEADER type 0x{type_byte:02x} not recognized by uni-stream classifier",
	);
}
