// Copyright PodeTelar contributors. MIT licensed.
package telemetry

import (
	"testing"
	"time"

	"github.com/livekit/protocol/livekit"
	"google.golang.org/protobuf/types/known/timestamppb"
)

func TestPodeTelarUploadQuality(t *testing.T) {
	started := time.Now().Add(-5 * time.Second)
	stream := &livekit.AnalyticsStream{
		StartTime:      timestamppb.New(started),
		EndTime:        timestamppb.New(started.Add(5 * time.Second)),
		PrimaryPackets: 500,
		PaddingPackets: 100,
		PacketsLost:    5,
		PrimaryBytes:   250000,
		Rtt:            63,
		Jitter:         20000,
	}
	stat := &livekit.AnalyticsStat{Streams: []*livekit.AnalyticsStream{stream}}
	window, valid := screenUploadWindow(stat)
	if !valid || window.packets != 600 || window.lost != 5 || window.bytes != 250000 || window.rttMs != 0 || window.jitterUs != 20000 {
		t.Fatal("Screen upload measurement did not match the SFU counters")
	}
	participant := "fixture-publisher"
	recordUploadQuality("fixture-room", participant, "turn", 50, started.UnixNano(), stat)
	stable := uploadQuality.windows[uploadQualityKey{"fixture-room", participant, "turn"}]
	if stable.rttMs != 50 {
		t.Fatal("Publisher ICE RTT was not recorded")
	}
	recordUploadQuality("fixture-room", participant, "turn", 500, started.Add(time.Second).UnixNano(), stat)
	transition := uploadQuality.windows[uploadQualityKey{"fixture-room", participant, "unknown"}]
	if transition.rttMs != 0 || transition.ended.IsZero() {
		t.Fatal("A route transition received a path-specific RTT")
	}
	stream.EndTime = timestamppb.New(started.Add(time.Hour))
	if _, valid := screenUploadWindow(stat); valid {
		t.Fatal("Oversized sampling window was accepted")
	}
}
