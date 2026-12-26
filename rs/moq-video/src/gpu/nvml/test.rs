use super::*;

unsafe extern "C" fn shutdown() -> Status {
	SUCCESS
}

unsafe extern "C" fn memory(_: Handle, memory: *mut RawMemory) -> Status {
	// SAFETY: `Device::read` passes a live local.
	unsafe {
		*memory = RawMemory {
			total: 8 << 30,
			free: 3 << 30,
			used: 5 << 30,
		}
	};
	SUCCESS
}

unsafe extern "C" fn sessions(_: Handle, sessions: *mut c_uint, _: *mut c_uint, _: *mut c_uint) -> Status {
	// SAFETY: as above.
	unsafe { *sessions = 4 };
	SUCCESS
}

unsafe extern "C" fn encoder(_: Handle, percent: *mut c_uint, _: *mut c_uint) -> Status {
	// SAFETY: as above.
	unsafe { *percent = 52 };
	SUCCESS
}

/// `NVML_ERROR_NOT_SUPPORTED`, having written a value the caller must not use.
unsafe extern "C" fn unsupported(_: Handle, percent: *mut c_uint, _: *mut c_uint) -> Status {
	// SAFETY: as above.
	unsafe { *percent = 99 };
	3
}

unsafe extern "C" fn lost(_: Handle, _: *mut c_uint, _: *mut c_uint) -> Status {
	GPU_IS_LOST
}

fn device(decoder: EngineUtilization) -> Device {
	Device {
		api: Api {
			shutdown,
			memory,
			encoder_stats: sessions,
			encoder,
			decoder,
		},
		handle: std::ptr::null_mut(),
		_library: None,
	}
}

#[test]
fn an_unsupported_value_is_absent_and_the_rest_stand() {
	assert_eq!(
		device(unsupported).read(),
		Reading {
			lost: false,
			encoders: Some(4),
			memory: Some(Memory {
				used: 5 << 30,
				total: 8 << 30,
			}),
			utilization: Utilization {
				encoder: Some(0.52),
				decoder: None,
			},
		}
	);
}

#[test]
fn any_call_can_report_the_device_lost() {
	assert!(device(lost).read().lost);
}

#[test]
fn spells_the_uuid_as_nvml_does() {
	let uuid = std::array::from_fn(|i| i as u8 * 0x11);
	assert_eq!(name(uuid), "GPU-00112233-4455-6677-8899-aabbccddeeff");
}
