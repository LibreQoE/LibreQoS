import {DashboardGraph} from "./dashboard_graph";
import {lerpGreenToRedViaOrange} from "../helpers/scaling";
import {applyCircuitDeviceChartTheme} from "./circuit_device_chart_theme";
import {BUCKET_MS, N_ITEMS, computeYAxisMax, histogramModel} from "./latency_histogram_model.mjs";

export {N_ITEMS};

/**
 * 50 x 10 ms latency histogram fed by a server-provided count vector.
 *
 * `messages` names what the graph measures: the axis name, the y-axis label and
 * the three tooltip lines. Each host graph supplies its own, so every message
 * keeps a literal `t()` call site the extractor can see.
 */
export class LatencyHistogram extends DashboardGraph {
    constructor(id, messages, {circuitTheme = false} = {}) {
        super(id);
        if (this.dom && this.dom.classList) {
            this.dom.classList.remove("muted");
        }
        this.circuitTheme = circuitTheme;
        let d = [];
        let axis = [];
        for (let i=0; i<N_ITEMS; i++) {
            d.push({
                value: i,
                itemStyle: {color: lerpGreenToRedViaOrange(N_ITEMS-i, N_ITEMS)},
            });
            axis.push((i*BUCKET_MS).toString());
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
                        let bucketMs = index * BUCKET_MS;
                        let bucketRangeEnd = bucketMs + BUCKET_MS;
                        let samples = this.rawCounts[index] || 0;
                        let percentage = params[0].value.toFixed(2);
                        return [
                            messages.range(bucketMs, bucketRangeEnd),
                            messages.samples(samples),
                            messages.percentage(percentage),
                        ].join("<br/>");
                    }
                    return '';
                }
            },
            xAxis: {
                type: 'category',
                data: axis,
                name: messages.axisName,
                nameLocation: 'middle',
                nameGap: 40,
                axisLabel: {
                    formatter: (val) => `${val}ms`,
                },
            },
            yAxis: {
                type: 'value',
                name: messages.yAxisName,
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
        if (this.circuitTheme) {
            applyCircuitDeviceChartTheme(this.option);
        }
        this.option && this.chart.setOption(this.option);
    }

    onThemeChange() {
        super.onThemeChange();
        if (!this.circuitTheme) {
            return;
        }
        applyCircuitDeviceChartTheme(this.option);
        this.chart.setOption(this.option);
    }

    /** `counts` is the per-bucket sample vector; empty means no sample yet. */
    update(counts) {
        this.chart.hideLoading();
        const model = histogramModel(counts);
        this.rawCounts = model.counts;
        for (let i=0; i<N_ITEMS; i++) {
            this.option.series.data[i].value = model.percentages[i];
        }
        this.max = computeYAxisMax(model.maxPercent);
        this.chart.setOption(this.option);
    }
}
