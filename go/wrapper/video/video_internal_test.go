package video

import (
	"context"
	"testing"
	"time"

	"moq.dev/moq"
	"moq.dev/moq/media"
)

// A negative join is refused before the generated converter would panic on it.
func TestRefusesNegativeJoin(t *testing.T) {
	broadcast, err := moq.NewBroadcastProducer()
	if err != nil {
		t.Fatal(err)
	}
	defer broadcast.Close()
	catalog, err := media.NewCatalogProducer(broadcast)
	if err != nil {
		t.Fatal(err)
	}

	// Everything but the join is valid, so only the duration check can refuse it.
	negative := -time.Millisecond
	input := EncoderInput{Format: RgbaPixelFormat(), Width: 320, Height: 240, Framerate: FrameRate{Numerator: 30, Denominator: 1}}
	output := EncoderOutput{Codec: H264Codec(), Backend: SoftwareBackend(), Join: &negative}
	if _, err := NewProducer(context.Background(), catalog, ProducerOptions{Input: input, Output: output}); err == nil {
		t.Fatal("a producer opened with a negative join, want an error")
	}
	if _, err := NewEncoder(context.Background(), input, output); err == nil {
		t.Fatal("an encoder opened with a negative join, want an error")
	}
}

func TestEncoderPreset(t *testing.T) {
	quality := PresetQuality
	for _, preset := range []*Preset{nil, &quality} {
		output, err := (EncoderOutput{Preset: preset}).ffi()
		if err != nil {
			t.Fatal(err)
		}
		if output.Preset != preset {
			t.Fatalf("encoder preset = %v, want %v", output.Preset, preset)
		}
	}
}
