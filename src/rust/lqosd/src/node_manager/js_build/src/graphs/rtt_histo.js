import {DashboardGraph} from "./dashboard_graph";
import {lerpGreenToRedViaOrange} from "../helpers/scaling";
import {t} from "../i18n/index.js";

export const N_ITEMS = 50;

function computeYAxisMax(maxPercent) {
    if (!Number.isFinite(maxPercent) || maxPercent <= 0) {
        return 1;
    }

    const padded = maxPercent * 1.1;
    if (padded <= 5) {
        return 5;
    }
    if (padded <= 10) {
        return 10;
    }
    if (padded <= 25) {
        return 25;
    }
    if (padded <= 50) {
        return 50;
    }
    return Math.min(100, Math.ceil(padded / 10) * 10);
}

export class RttHistogram extends DashboardGraph {
    constructor(id) {
        super(id);
        let d = [];
        let axis = [];
        for (let i=0; i<N_ITEMS; i++) {
            d.push({
                value: i,
                itemStyle: {color: lerpGreenToRedViaOrange(N_ITEMS-i, N_ITEMS)},
            });
            axis.push((i*10).toString());
        }
        this.max = 1;
        this.rawCounts = []; // Store raw sample counts
        this.option = {
            grid: {
                left: 44,
                right: 10,
                top: 12,
                bottom: 24,
                containLabel: true,
            },
            tooltip: {
                trigger: 'axis',
                axisPointer: {
                    type: 'shadow',
                },
                formatter: (params) => {
                    if (params && params[0]) {
                        let index = params[0].dataIndex;
                        let rttMs = index * 10;
                        let rttRangeEnd = rttMs + 10;
                        let samples = this.rawCounts[index] || 0;
                        let percentage = params[0].value.toFixed(2);
                        return [
                            t("graph.rtt_histo.tooltip_rtt", {start: rttMs, end: rttRangeEnd}),
                            t("graph.rtt_histo.tooltip_samples", {samples}),
                            t("graph.rtt_histo.tooltip_percentage", {percentage}),
                        ].join("<br/>");
                    }
                    return '';
                }
            },
            xAxis: {
                type: 'category',
                data: axis,
                axisLabel: {
                    formatter: (val) => `${val}ms`,
                },
            },
            yAxis: {
                type: 'value',
                name: t("graph.rtt_histo.percent_of_samples"),
                nameLocation: 'middle',
                nameGap: 34,
                nameTextStyle: { fontSize: 10 },
                axisLabel: {
                    formatter: (val) => `${val}%`,
                },
                min: () => 0,
                max: () => this.max,
            },
            series: {
                data: d,
                type: 'bar',
                barMaxWidth: 14,
                itemStyle: {
                    borderRadius: [3, 3, 0, 0],
                },
            }
        };
        this.option && this.chart.setOption(this.option);
    }

    update(rtt) {
        this.chart.hideLoading();
        let sum = 0;
        this.rawCounts = [...rtt]; // Store raw counts
        rtt.forEach((v) => {
            sum += v;
        });
        let maxPercent = 0;
        for (let i=0; i<N_ITEMS; i++) {
            const pct = sum > 0 ? (rtt[i] / sum) * 100 : 0;
            if (pct > maxPercent) {
                maxPercent = pct;
            }
            this.option.series.data[i].value = pct;
        }
        this.max = computeYAxisMax(maxPercent);
        this.chart.setOption(this.option);
    }
}
