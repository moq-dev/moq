use super::*;
use std::f32::consts::FRAC_PI_2;

#[test]
fn turning_leaves_position_fixed_and_walking_follows_yaw() {
	let mut camera = Camera::default();
	let start = camera.position;
	camera.turn(1.0, 2.0, FRAC_PI_2 / LOOK_SPEED);
	assert_eq!(camera.position, start);
	assert_eq!(camera.pitch, 1.52);
	camera.walk(0.0, 1.0, 1.0);
	assert!((camera.position.0 - WALK_SPEED).abs() < 1e-5);
	assert_eq!(camera.position.1, start.1);
	assert!(camera.position.2.abs() < 1e-5);
}

#[test]
fn diagonal_walking_preserves_speed() {
	let mut camera = Camera::default();
	camera.walk(-1.0, 1.0, 0.5);
	assert!(camera.position.0 < 0.0 && camera.position.2 > 0.0);
	assert!((camera.position.0.hypot(camera.position.2) - WALK_SPEED / 2.0).abs() < 1e-6);
}

#[test]
fn intersections_include_cube_exit_and_cone_base() {
	let ahead = Vec3(0.0, 0.0, 1.0);
	assert_eq!(sphere(Vec3(0.0, 0.0, -4.0), ahead, 1.0).unwrap().0, 3.0);
	assert_eq!(cube(Vec3(0.0, 0.0, 0.0), ahead, 1.0), Some((1.0, ahead)));
	let up = Vec3(0.0, 1.0, 0.0);
	assert_eq!(cone(Vec3(0.0, -3.0, 0.0), up, 1.0, 2.0), Some((1.0, up * -1.0)));
}

#[test]
fn default_frame_contains_all_three_objects() {
	let mut pixels = vec![0; WIDTH * HEIGHT];
	Camera::default().render(&mut pixels);
	let row = &pixels[HEIGHT / 2 * WIDTH..][..WIDTH];
	assert!(row[..WIDTH / 3].iter().any(|pixel| (pixel >> 16) > 120));
	assert!(row[WIDTH / 3..2 * WIDTH / 3].iter().any(|pixel| (pixel & 255) > 155));
	assert!(
		row[2 * WIDTH / 3..]
			.iter()
			.any(|pixel| ((pixel >> 8) & 255) > (pixel & 255) + 30)
	);
}
