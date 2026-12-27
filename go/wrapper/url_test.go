package moq_test

import (
	"testing"

	"moq.dev/moq"
)

func TestURLHelpers(t *testing.T) {
	redacted, err := moq.RedactURL("https://user:pass@[::1]:8443/room?jwt=secret#frag")
	if err != nil || redacted != "https://[::1]:8443/room" {
		t.Fatalf("RedactURL = %q, %v", redacted, err)
	}
	jwt, err := moq.ExtractJWT("https://relay/?jwt=&jwt=first&jwt=second")
	if err != nil || jwt == nil || *jwt != "first" {
		t.Fatalf("ExtractJWT = %v, %v", jwt, err)
	}
}
