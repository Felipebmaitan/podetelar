// Copyright PodeTelar contributors. MIT licensed.
// Extends the separately Apache-2.0-licensed LiveKit server.
package telemetry

import (
	"sync"
	"time"

	"github.com/livekit/protocol/livekit"
	prom "github.com/prometheus/client_golang/prometheus"
)

type uploadQualityKey struct{ room, participant, route string }

type uploadQualityWindow struct {
	started, ended       time.Time
	packets, lost, bytes uint64
	rttMs, jitterUs      uint32
}

func screenUploadWindow(stat *livekit.AnalyticsStat) (uploadQualityWindow, bool) {
	summary, valid := CondenseStat(stat)
	duration := summary.EndTime.Sub(summary.StartTime)
	if !valid || summary.Packets == 0 || summary.PacketsLost > summary.Packets || duration < time.Second || duration > 15*time.Second {
		return uploadQualityWindow{}, false
	}
	window := uploadQualityWindow{
		started: summary.StartTime,
		ended:   summary.EndTime,
		packets: uint64(summary.Packets),
		lost:    uint64(summary.PacketsLost),
		bytes:   summary.Bytes,
	}
	for _, stream := range stat.Streams {
		window.rttMs = max(window.rttMs, stream.Rtt)
		window.jitterUs = max(window.jitterUs, stream.Jitter)
	}
	return window, true
}

type uploadQualityCollector struct {
	sync.Mutex
	windows map[uploadQualityKey]uploadQualityWindow
	desc    *prom.Desc
}

var uploadQuality = &uploadQualityCollector{
	windows: make(map[uploadQualityKey]uploadQualityWindow),
	desc:    prom.NewDesc("podetelar_screen_upload_window", "Latest SFU screen-upload measurement window per participant and ICE route", []string{"room", "participant", "route", "field"}, nil),
}

func init() { prom.MustRegister(uploadQuality) }

func (c *uploadQualityCollector) Describe(ch chan<- *prom.Desc) { ch <- c.desc }

func (c *uploadQualityCollector) Collect(ch chan<- prom.Metric) {
	c.Lock()
	defer c.Unlock()
	for key, window := range c.windows {
		if time.Since(window.ended) > time.Minute {
			delete(c.windows, key)
			continue
		}
		values := [...]struct {
			field string
			value float64
		}{
			{"ended_ms", float64(window.ended.UnixMilli())},
			{"duration_ms", float64(window.ended.Sub(window.started).Milliseconds())},
			{"packets", float64(window.packets)},
			{"lost", float64(window.lost)},
			{"bytes", float64(window.bytes)},
			{"rtt_ms", float64(window.rttMs)},
			{"jitter_us", float64(window.jitterUs)},
		}
		for _, value := range values {
			ch <- prom.MustNewConstMetric(c.desc, prom.GaugeValue, value.value, key.room, key.participant, key.route, value.field)
		}
	}
}

func recordUploadQuality(room, participant, route string, stat *livekit.AnalyticsStat) {
	window, valid := screenUploadWindow(stat)
	if !valid {
		return
	}
	key := uploadQualityKey{room, participant, route}
	uploadQuality.Lock()
	defer uploadQuality.Unlock()
	if prior, exists := uploadQuality.windows[key]; exists {
		if !window.ended.After(prior.ended) {
			return
		}
	} else if len(uploadQuality.windows) >= 512 {
		return
	}
	uploadQuality.windows[key] = window
}
