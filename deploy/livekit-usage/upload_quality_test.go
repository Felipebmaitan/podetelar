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
		PacketsLost:    5,
		PrimaryBytes:   250000,
		Rtt:            63,
		Jitter:         20000,
	}
	stat := &livekit.AnalyticsStat{Streams: []*livekit.AnalyticsStream{stream}}
	window, valid := screenUploadWindow(stat)
	if !valid || window.packets != 500 || window.lost != 5 || window.bytes != 250000 || window.rttMs != 63 || window.jitterUs != 20000 {
		t.Fatal("Screen upload measurement did not match the SFU counters")
	}
	stream.EndTime = timestamppb.New(started.Add(time.Hour))
	if _, valid := screenUploadWindow(stat); valid {
		t.Fatal("Oversized sampling window was accepted")
	}
}
