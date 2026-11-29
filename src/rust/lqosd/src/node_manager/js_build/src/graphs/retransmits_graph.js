import {DashboardGraph} from "./dashboard_graph";
import {RingBuffer} from "../lq_js_common/helpers/ringbuffer";
import {GraphOptionsBuilder} from "../lq_js_common/e_charts/chart_builder";
import {t} from "../i18n/index.js";

const RING_SIZE = 60 * 5; // 5 Minutes

export class RetransmitsGraph extends DashboardGraph {
    constructor(id) {
        super(id);
        this.ringbuffer = new RingBuffer(RING_SIZE);

        this.option = new GraphOptionsBuilder()
            .withSequenceAxis(0, RING_SIZE)
            .withScaledAbsYAxisPercent(t("graph.axis.retransmits"), 40)
            .build();

        this.option.grid = { left: 50, right: 10, top: 10, bottom: 26, containLabel: true };
        this.option.tooltip = {
            trigger: 'axis',
            axisPointer: { type: 'line' },
            formatter: (params) => {
                if (!params || params.length === 0) return '';
                return params.map((p) => {
                    const val = Math.abs(Number(p.value) || 0).toFixed(2);
                    return `<div>${p.marker}${p.seriesName}: <b>${val}%</b></div>`;
                }).join('');
            },
        };
        this.option.legend = {
            orient: "horizontal",
            right: 10,
            bottom: 0,
            selectMode: false,
            data: [
                {
                    name: t("graph.series.download"),
                    icon: 'roundRect',
                },
                {
                    name: t("graph.series.upload"),
                    icon: 'roundRect',
                },
            ],
        };
        this.option.series = [
            {
                name: t("graph.series.download"),
                data: [],
                type: 'line',
                symbol: 'none',
                lineStyle: { width: 1.5 },
                areaStyle: { opacity: 0.14 },
            },
            {
                name: t("graph.series.upload"),
                data: [],
                type: 'line',
                symbol: 'none',
                lineStyle: { width: 1.5 },
                areaStyle: { opacity: 0.14 },
            },
        ];
        this.option && this.chart.setOption(this.option);
    }

    update(down, up, tcp_down, tcp_up) {
        if (tcp_down === 0) {
            tcp_down = 1;
        }
        if (tcp_up === 0) {
            tcp_up = 1;
        }
        up = (up / tcp_up) * 100.0; // Percentage
        down = (down / tcp_down) * 100.0; // Percentage
        this.chart.hideLoading();
        this.ringbuffer.push(down, 0 - up);

        let series = this.ringbuffer.series();
        this.option.series[0].data = series[0];
        this.option.series[1].data = series[1];

        this.chart.setOption(this.option);
    }
}