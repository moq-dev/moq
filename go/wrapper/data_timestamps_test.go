package moq_test

import (
	"context"
	"encoding/json"
	"errors"
	"reflect"
	"testing"

	"moq.dev/moq"
	moqjson "moq.dev/moq/json"
)

// A 90 kHz tick has no exact microsecond count, so it survives only as a record.
var tick = moq.TimestampFromScale(1, 90_000)

func ninetyKHz() *moq.TrackInfo {
	scale := uint64(90_000)
	return &moq.TrackInfo{Timescale: &scale}
}

// Every producer carries an exact timestamp or a present zero, a raw frame on a
// scale-less track its unscaled group key too, and the raw reader gets back exactly
// what was written. JSON writes need a timescale, so they have no scale-less case.
func TestDataTimestamps(t *testing.T) {
	timestamps := []struct {
		name string
		at   moq.Timestamp
	}{
		// The track's first group is key 0.
		{"unscaled", moq.Unscaled(0)},
		{"zero", moq.TimestampFromScale(0, 90_000)},
		{"tick", tick},
	}
	for _, mode := range []string{"frame", "json snapshot", "json stream"} {
		for _, timestamp := range timestamps {
			if timestamp.at.Scale == nil && mode != "frame" {
				continue
			}
			t.Run(mode+"/"+timestamp.name, func(t *testing.T) {
				ctx, cancel := context.WithTimeout(context.Background(), testTimeout)
				defer cancel()
				broadcast, err := moq.NewBroadcastProducer()
				if err != nil {
					t.Fatal(err)
				}
				defer broadcast.Close()
				var info *moq.TrackInfo
				if timestamp.at.Scale != nil {
					info = ninetyKHz()
				}
				track, err := broadcast.PublishTrack("data", info)
				if err != nil {
					t.Fatal(err)
				}
				consumer, err := track.Consume(nil)
				if err != nil {
					t.Fatal(err)
				}
				defer consumer.Cancel()
				payload := []byte("opaque payload")
				if err := publishData(mode, broadcast, track, payload, timestamp.at); err != nil {
					t.Fatal(err)
				}
				frame, err := consumer.ReadFrame(ctx)
				if err != nil {
					t.Fatal(err)
				}
				if frame == nil {
					t.Fatal("missing frame")
				}
				want := timestamp.at
				if !reflect.DeepEqual(frame.Timestamp, want) {
					t.Fatalf("timestamp = %+v, want %+v", frame.Timestamp, want)
				}
				if mode == "json snapshot" || mode == "json stream" {
					var value map[string]int
					if err := json.Unmarshal(frame.Payload, &value); err != nil {
						t.Fatal(err)
					}
					if value["n"] != 1 {
						t.Fatalf("payload = %s", frame.Payload)
					}
				} else if string(frame.Payload) != string(payload) {
					t.Fatalf("payload = %q", frame.Payload)
				}
			})
		}
	}
}

// publishData writes one value at timestamp through the producer mode names, then finishes.
func publishData(mode string, broadcast *moq.BroadcastProducer, track *moq.TrackProducer, payload []byte, timestamp moq.Timestamp) error {
	switch mode {
	case "frame":
		return track.WriteFrame(moq.Frame{Payload: payload, Timestamp: timestamp})
	case "json snapshot":
		producer, err := moqjson.NewSnapshotProducer(broadcast, track, moqjson.SnapshotOptions{})
		if err != nil {
			return err
		}
		if err := producer.Update(map[string]int{"n": 1}, timestamp); err != nil {
			return err
		}
		return producer.Finish()
	case "json stream":
		producer, err := moqjson.NewStreamProducer(broadcast, track)
		if err != nil {
			return err
		}
		if err := producer.Append(map[string]int{"n": 1}, timestamp); err != nil {
			return err
		}
		return producer.Finish()
	}
	panic("unknown mode " + mode)
}

// A zero scale, or a value or scale past what the wire carries, is refused rather
// than clamped, from a raw frame and a data producer alike.
func TestTimestampRefused(t *testing.T) {
	for _, bad := range []struct {
		name string
		at   moq.Timestamp
	}{
		{"zero scale", moq.TimestampFromScale(1, 0)},
		{"scale 2^62", moq.TimestampFromScale(1, 1<<62)},
		{"value 2^61", moq.TimestampFromScale(1<<61, 90_000)},
	} {
		for _, mode := range []string{"frame", "json stream"} {
			t.Run(mode+"/"+bad.name, func(t *testing.T) {
				broadcast, err := moq.NewBroadcastProducer()
				if err != nil {
					t.Fatal(err)
				}
				defer broadcast.Close()
				track, err := broadcast.PublishTrack("data", ninetyKHz())
				if err != nil {
					t.Fatal(err)
				}
				if err := publishData(mode, broadcast, track, []byte("x"), bad.at); !errors.Is(err, moq.ErrTimeOverflow) {
					t.Fatalf("err = %v, want ErrTimeOverflow", err)
				}
			})
		}
	}
}

// A repeated clock reading lands past what the track holds, through the JSON producers too.
func TestAtOrAfter(t *testing.T) {
	broadcast, err := moq.NewBroadcastProducer()
	if err != nil {
		t.Fatal(err)
	}
	defer broadcast.Close()
	publish := func(name string, info *moq.TrackInfo) *moq.TrackProducer {
		t.Helper()
		track, err := broadcast.PublishTrack(name, info)
		if err != nil {
			t.Fatal(err)
		}
		return track
	}
	expect := func(want uint64, atOrAfter func(moq.Timestamp) (moq.Timestamp, error)) {
		t.Helper()
		got, err := atOrAfter(tick)
		if err != nil {
			t.Fatal(err)
		}
		if at := moq.TimestampFromScale(want, 90_000); !reflect.DeepEqual(got, at) {
			t.Fatalf("timestamp = %+v, want %+v", got, at)
		}
	}

	raw := publish("raw", ninetyKHz())
	expect(1, raw.AtOrAfter)
	group, err := raw.AppendGroup(moq.Frame{Payload: []byte("x"), Timestamp: tick})
	if err != nil {
		t.Fatal(err)
	}
	if err := group.FinishAt(20); err != nil {
		t.Fatal(err)
	}
	expect(20, raw.AtOrAfter)

	snapshot, err := moqjson.NewSnapshotProducer(broadcast, publish("snapshot", ninetyKHz()), moqjson.SnapshotOptions{})
	if err != nil {
		t.Fatal(err)
	}
	if err := snapshot.Update(1, tick); err != nil {
		t.Fatal(err)
	}
	expect(2, snapshot.AtOrAfter)

	window, err := moqjson.NewWindowProducer(publish("window", ninetyKHz()), moqjson.WindowOptions{})
	if err != nil {
		t.Fatal(err)
	}
	if err := window.Push(1, tick); err != nil {
		t.Fatal(err)
	}
	expect(2, window.AtOrAfter)

	if _, err := publish("untimed", nil).AtOrAfter(tick); err == nil {
		t.Fatal("an untimed track moved a clock stamp")
	}
}
