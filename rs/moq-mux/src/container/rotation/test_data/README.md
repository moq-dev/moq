# Rotated fixtures

Two 64x48 H.264 frames with 4:3 samples, turned 90 degrees clockwise. ffmpeg 9.0.2 wrote each
container, so they check our reading of its rotation against another writer's:

```sh
ffmpeg -f lavfi -i testsrc=size=64x48:rate=10:duration=0.2 -vf setsar=4/3 -c:v libx264 \
  -preset veryslow -crf 40 -pix_fmt yuv420p -bsf:v filter_units=remove_types=6 \
  -fflags +bitexact -flags:v +bitexact upright.mp4
# -display_rotation counts counterclockwise.
ffmpeg -display_rotation -90 -i upright.mp4 -c copy -fflags +bitexact rotated.mp4
ffmpeg -display_rotation -90 -i upright.mp4 -c copy -fflags +bitexact rotated.mkv
ffmpeg -display_rotation -90 -i upright.mp4 -c copy -fflags +bitexact \
  -movflags empty_moov+default_base_moof+frag_keyframe rotated.frag.mp4
```

The tests turn them the other ways by overwriting the `tkhd` matrix or the `ProjectionPoseRoll`
with the values ffmpeg writes for those.
