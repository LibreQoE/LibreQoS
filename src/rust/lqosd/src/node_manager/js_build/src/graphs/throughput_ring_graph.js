import {DashboardGraph} from "./dashboard_graph";
import {pulsePalette} from "./live_traffic_pulse_canvas";
import {GraphOptionsBuilder} from "../lq_js_common/e_charts/chart_builder";
import {t} from "../i18n/index.js";
import {
    normalizeDownUpOrder,
    scaleNumber,
} from "../lq_js_common/helpers/scaling";

function formatTime(ts) {
    const d = new Date(ts);
    return d.toLocaleTimeString('en-US', { hour12: false });
}

export class ThroughputRingBufferGraph extends DashboardGraph {
    constructor(id, windowSeconds = 300) {
        super(id);
        this.ringbuffer = new RingBuffer(windowSeconds);

        this.option = new GraphOptionsBuilder()
            .withSequenceAxis(0, windowSeconds)
            .withScaledAbsYAxis(t("graph.axis.throughput_bps"), 40)
            .build();

        // `.64.2.3` (B): a TIGHT grid. ECharts' default (top:60/bottom:60) burned
        // ~120px of the 250px container. `left: 52` reserves room for the rotated
        // y-axis NAME (`withScaledAbsYAxis` nameGap:40) — `containLabel` covers the
        // tick labels only, not the name.
        this.option.grid = { left: 52, right: 8, top: 8, bottom: 4, containLabel: true };
        // The Mapped/Unmapped legend moved OUT of the plot into the widget handle
        // (the dashlet renders it) so it no longer steals plot height.
        const p = pulsePalette();
        this.option.series = [
            {
                name: 'shaped0',
                data: [],
                type: 'line',
                stack: 'shaped',
                lineStyle: {
                    width: 1.5,
                    color: p.mappedUp,
                },
                symbol: 'none',
                areaStyle: {
                    color: p.mappedUp,
                    opacity: 0.28,
                },
            },
            {
                name: t("graph.series.mapped_traffic"),
                data: [],
                type: 'line',
                stack: 'shaped',
                lineStyle: {
                    width: 1.5,
                    color: p.mapped,
                },
                symbol: 'none',
                areaStyle: {
                    color: p.mapped,
                    opacity: 0.28,
                }

            },
            {
                name: 'unshaped0',
                data: [],
                type: 'line',
                lineStyle: {
                    width: 1.5,
                    color: p.unmapped,
                },
                symbol: 'none',
            },
            {
                name: t("graph.series.unmapped_traffic"),
                data: [],
                type: 'line',
                lineStyle: {
                    width: 1.5,
                    color: p.unmapped,
                },
                symbol: 'none',
            },
        ];

        // Add axisPointer and tooltip with time display
        this.option.tooltip = {
            trigger: 'axis',
            axisPointer: {
                type: 'cross',
                link: [{ xAxisIndex: 'all' }],
            },
            formatter: (params) => {
                // params is an array of series data at the hovered index
                // Find the timestamp from the ringbuffer
                if (!params || params.length === 0) return '';
                const idx = params[0].dataIndex;
                const ts = this.ringbuffer.getTimestamp(idx);
                let s = `<div><b>${t("graph.tooltip.time")}</b> ${formatTime(ts)}</div>`;
                const labels = {
                    shaped0: t("graph.series.mapped_traffic"),
                    unshaped0: t("graph.series.unmapped_traffic"),
                };
                for (const p of params) {
                    const label = labels[p.seriesName] || p.seriesName;
                    s += `<div><span style="display:inline-block;margin-right:6px;border-radius:50%;width:8px;height:8px;background-color:${p.color};"></span>${label}: <b>${scaleNumber(Math.abs(p.value), 1)}</b></div>`;
                }
                return s;
            }
        };
        this.option && this.chart.setOption(this.option);
    }

    onThemeChange() {
        super.onThemeChange();
        const p = pulsePalette();
        this.option.series[0].lineStyle.color = p.mappedUp;
        this.option.series[0].areaStyle.color = p.mappedUp;
        this.option.series[1].lineStyle.color = p.mapped;
        this.option.series[1].areaStyle.color = p.mapped;
        this.option.series[2].lineStyle.color = p.unmapped;
        this.option.series[3].lineStyle.color = p.unmapped;

        this.chart.setOption(this.option);
    }

    update(shaped, unshaped) {
        this.chart.hideLoading();
        this.ringbuffer.push(shaped, unshaped, Date.now());

        let data = this.ringbuffer.series();
        this.option.series[0].data = data[0];
        this.option.series[1].data = data[1];
        this.option.series[2].data = data[2];
        this.option.series[3].data = data[3];

        this.chart.setOption(this.option);
    }
}

class RingBuffer {
    constructor(size) {
        this.size = size;
        let data = [];
        for (let i=0; i<size; i++) {
            data.push([0, 0, 0, 0, 0]); // Add timestamp as 5th element
        }
        this.head = 0;
        this.data = data;
    }

    push(shaped, unshaped, timestamp) {
        const shapedPair = normalizeDownUpOrder(shaped, 0);
        const unshapedPair = normalizeDownUpOrder(unshaped, 0);
        this.data[this.head][1] = shapedPair.down;
        this.data[this.head][0] = 0.0 - shapedPair.up;
        this.data[this.head][2] = unshapedPair.down;
        this.data[this.head][3] = 0.0 - unshapedPair.up;
        this.data[this.head][4] = timestamp || Date.now();
        this.head += 1;
        this.head %= this.size;
    }

    getTimestamp(idx) {
        // idx is the logical index in the chart (0 = oldest)
        // Map to physical index in ring buffer
        let physical = (this.head + idx) % this.size;
        return this.data[physical][4];
    }

    series() {
        let result = [
            [], [], [], []
        ];
        for (let i=this.head; i<this.size; i++) {
            for (let j=0; j<4; j++) {
                result[j].push(this.data[i][j]);
            }
        }
        for (let i=0; i<this.head; i++) {
            for (let j=0; j<4; j++) {
                result[j].push(this.data[i][j]);
            }
        }
        return result;
    }
}
