use super::*;

/// A picture whose every sample is distinct from its neighbours.
fn picture(size: Size) -> I420 {
	let data = (0..I420::len(size).unwrap()).map(|at| at as u8).collect();
	I420::new(size, data).unwrap()
}

/// Buffers with one plane per entry of `sizes`, filled with a byte no copy writes.
fn planes(sizes: &[usize]) -> Vec<Vec<u8>> {
	sizes.iter().map(|size| vec![0xee; *size]).collect()
}

fn write(picture: &I420, layout: &Layout, buffer: &mut Vec<Vec<u8>>) -> Result<(), Error> {
	picture.write_planes(layout, buffer, |buffer, plane| {
		buffer.get_mut(plane).map(Vec::as_mut_slice)
	})
}

fn read(buffer: &[Vec<u8>], layout: &Layout, size: Size) -> Result<I420, Error> {
	I420::read_planes(layout, size, |plane| buffer.get(plane).map(Vec::as_slice))
}

fn at(plane: usize, offset: usize, stride: usize) -> Component {
	Component { plane, offset, stride }
}

/// Interleaved chroma goes U first, and the padding a driver put around the
/// picture is left alone.
#[test]
fn writing_respects_the_layout() {
	let size = Size::new(4, 2);
	let picture = I420::new(size, vec![0, 1, 2, 3, 4, 5, 6, 7, 10, 11, 20, 21]).unwrap();
	let layout = Layout {
		y: at(0, 0, 6),
		u: at(0, 18, 6),
		v: None,
	};
	let mut buffer = planes(&[24]);
	write(&picture, &layout, &mut buffer).unwrap();
	#[rustfmt::skip]
	assert_eq!(buffer[0], [
		0, 1, 2, 3, 0xee, 0xee,
		4, 5, 6, 7, 0xee, 0xee,
		0xee, 0xee, 0xee, 0xee, 0xee, 0xee,
		10, 20, 11, 21, 0xee, 0xee,
	]);
}

/// Reading undoes writing for every raw format, a cropped origin included. The
/// two directions are separate code, so a stride or an interleave order that
/// disagreed between them would swap the colors of every frame.
#[test]
fn reading_undoes_writing() {
	let size = Size::new(8, 4);
	let picture = picture(size);
	let layouts = [
		// NV12, NM12, YU12, YM12.
		(vec![16 * 9], at(0, 18, 16), at(0, 16 * 6 + 18, 16), None),
		(vec![16 * 6, 16 * 3], at(0, 18, 16), at(1, 18, 16), None),
		(
			vec![16 * 9],
			at(0, 18, 16),
			at(0, 16 * 6 + 9, 8),
			Some(at(0, 16 * 6 + 8 * 3 + 9, 8)),
		),
		(
			vec![16 * 6, 8 * 3, 8 * 3],
			at(0, 18, 16),
			at(1, 9, 8),
			Some(at(2, 9, 8)),
		),
	];
	for (sizes, y, u, v) in layouts {
		let layout = Layout { y, u, v };
		let mut buffer = planes(&sizes);
		write(&picture, &layout, &mut buffer).unwrap();
		let back = read(&buffer, &layout, size).unwrap();
		assert_eq!(back.data(), picture.data(), "{layout:?}");
	}
}

/// A buffer smaller than the format implies, or one missing a plane, is an error
/// rather than a panic in the middle of a frame.
#[test]
fn a_short_buffer_errors() {
	let size = Size::new(8, 4);
	let picture = picture(size);
	let interleaved = Layout {
		y: at(0, 0, 8),
		u: at(1, 0, 8),
		v: None,
	};
	let planar = Layout {
		v: Some(at(2, 0, 4)),
		u: at(1, 0, 4),
		..interleaved
	};
	for (layout, sizes) in [
		(interleaved, vec![31, 16]),
		(interleaved, vec![32, 15]),
		(interleaved, vec![32]),
		(planar, vec![32, 8, 7]),
		(planar, vec![32, 8]),
	] {
		let mut buffer = planes(&sizes);
		assert!(
			write(&picture, &layout, &mut buffer).is_err(),
			"{layout:?} in {sizes:?}"
		);
		assert!(read(&buffer, &layout, size).is_err(), "{layout:?} in {sizes:?}");
	}
}
