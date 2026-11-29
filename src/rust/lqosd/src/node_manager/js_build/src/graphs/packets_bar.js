import {DashboardGraph} from "./dashboard_graph";
import {GraphOptionsBuilder} from "../lq_js_common/e_charts/chart_builder";
import {t} from "../i18n/index.js";
import {
    normalizeDownUpOrder,
    scaleNumber,
} from "../lq_js_common/helpers/scaling";

export class PacketsPerSecondBar extends DashboardGraph {
    constructor(id) {
        super(id);

        this.option = new GraphOptionsBuilder()
            .withSequenceAxis(0, 300)
            .withScaledAbsYAxis(t("graph.axis.packets"), 40)
            .withEmptySeries()
            .build();
        this.option.grid = { left: 52, right: 10, top: 26, bottom: 8, containLabel: true };
        this.option.legend = { data: [], top: 0, right: 8 };

        // Enable axisPointer and custom tooltip
        this.option.tooltip = {
            trigger: 'axis',
            axisPointer: {
                type: 'cross',
                link: { xAxisIndex: 'all' },
            },
            formatter: (params) => {
                // params is an array of series data at the hovered index
                let lines = [];
                params.forEach(param => {
                    if (param.data && typeof param.data === 'object') {
                        let val = Math.abs(param.data.value);
                        let ts = param.data.timestamp;
                        let dateStr = ts ? new Date(ts).toLocaleTimeString('en-US', { hour12: false }) : '';
                        lines.push(
                            param.marker + param.seriesName + ': ' + scaleNumber(val) + ' @ ' + dateStr
                        );
                    } else {
                        lines.push(
                            param.marker + param.seriesName + ': ' + scaleNumber(Math.abs(param.data))
                        );
                    }
                });
                return lines.join('<br>');
            }
        };

        let n = 0;
        let seriesTcpDown = {
            type: 'line',
            data: [],
            name: "TCP",
            symbol: 'none',
            lineStyle: { width: 1.5, color: window.graphPalette[n] },
            itemStyle: { color: window.graphPalette[n] },
            areaStyle: { color: window.graphPalette[n], opacity: 0.28 },
            stack: 'down',
        };
        let SeriesTcpUp = {
            type: 'line',
            data: [],
            name: "TCP",
            symbol: 'none',
            lineStyle: { width: 1.5, color: window.graphPalette[n] },
            itemStyle: { color: window.graphPalette[n] },
            areaStyle: { color: window.graphPalette[n], opacity: 0.28 },
            stack: 'up',
        };

        // ICMP
        n++;
        let seriesIcmpDown = {
            type: 'line',
            data: [],
            name: "ICMP",
            symbol: 'none',
            lineStyle: { width: 1.5, color: window.graphPalette[n] },
            itemStyle: { color: window.graphPalette[n] },
            areaStyle: { color: window.graphPalette[n], opacity: 0.28 },
            stack: 'down',
        };
        let SeriesIcmpUp = {
            type: 'line',
            data: [],
            name: "ICMP",
            symbol: 'none',
            lineStyle: { width: 1.5, color: window.graphPalette[n] },
            itemStyle: { color: window.graphPalette[n] },
            areaStyle: { color: window.graphPalette[n], opacity: 0.28 },
            stack: 'up',
        };

        // UDP
        n++;
        let seriesUdpDown = {
            type: 'line',
            data: [],
            name: "UDP",
            symbol: 'none',
            lineStyle: { width: 1.5, color: window.graphPalette[n] },
            itemStyle: { color: window.graphPalette[n] },
            areaStyle: { color: window.graphPalette[n], opacity: 0.28 },
            stack: 'down',
        };
        let SeriesUdpUp = {
            type: 'line',
            data: [],
            name: "UDP",
            symbol: 'none',
            lineStyle: { width: 1.5, color: window.graphPalette[n] },
            itemStyle: { color: window.graphPalette[n] },
            areaStyle: { color: window.graphPalette[n], opacity: 0.28 },
            stack: 'up',
        };

        this.option.series.push(seriesTcpDown);
        this.option.series.push(SeriesTcpUp);
        this.option.legend.data.push("TCP");

        this.option.series.push(seriesUdpDown);
        this.option.series.push(SeriesUdpUp);
        this.option.legend.data.push("UDP");

        this.option.series.push(seriesIcmpDown);
        this.option.series.push(SeriesIcmpUp);
        this.option.legend.data.push("ICMP");

        this.option && this.chart.setOption(this.option);
    }

    update(down, up, tcp, udp, icmp) {
        this.chart.hideLoading();
        const tcpPair = normalizeDownUpOrder(tcp, 0);
        const udpPair = normalizeDownUpOrder(udp, 0);
        const icmpPair = normalizeDownUpOrder(icmp, 0);

        const now = Date.now();
        this.option.series[0].data.push({ value: tcpPair.down, timestamp: now });
        if (this.option.series[0].data.length > 300) {
            this.option.series[0].data.shift();
        }
        this.option.series[1].data.push({ value: -tcpPair.up, timestamp: now });
        if (this.option.series[1].data.length > 300) {
            this.option.series[1].data.shift();
        }
        this.option.series[2].data.push({ value: udpPair.down, timestamp: now });
        if (this.option.series[2].data.length > 300) {
            this.option.series[2].data.shift();
        }
        this.option.series[3].data.push({ value: -udpPair.up, timestamp: now });
        if (this.option.series[3].data.length > 300) {
            this.option.series[3].data.shift();
        }
        this.option.series[4].data.push({ value: icmpPair.down, timestamp: now });
        if (this.option.series[4].data.length > 300) {
            this.option.series[4].data.shift();
        }
        this.option.series[5].data.push({ value: -icmpPair.up, timestamp: now });
        if (this.option.series[5].data.length > 300) {
            this.option.series[5].data.shift();
        }

        this.chart.setOption(this.option);
    }
}
