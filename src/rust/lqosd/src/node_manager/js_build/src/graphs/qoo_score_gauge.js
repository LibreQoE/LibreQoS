import {DashboardGraph} from "./dashboard_graph";
import {colorByQoqScore} from "../helpers/color_scales";

function qooMutedColor() {
    const dark = typeof document === "undefined"
        || document.documentElement.getAttribute("data-bs-theme") !== "light";
    return dark ? "#94a3b8" : "#64748b";
}

export class QooScoreGauge extends DashboardGraph {
    constructor(id) {
        super(id);

        this.gradient = new echarts.graphic.LinearGradient(
            0, 1, 0, 0,
            [
                { offset: 0.0, color: '#ff2a6d' },
                { offset: 0.5, color: '#ffd60a' },
                { offset: 1.0, color: '#1ef27d' },
            ]
        );
        const muted = qooMutedColor();

        this.option = {
            grid: {
                left: 26,
                right: 26,
                top: 20,
                bottom: 26,
            },
            xAxis: {
                type: 'category',
                data: ['QoO'],
                axisLine: { show: false },
                axisTick: { show: false },
                axisLabel: { show: false },
            },
            yAxis: {
                type: 'value',
                min: 0,
                max: 100,
                splitNumber: 4,
                axisLabel: { fontSize: 10, color: muted },
                axisTick: { show: false },
                splitLine: { show: false },
            },
            series: [
                // Background pill track (full 0..100 scale)
                {
                    type: 'bar',
                    data: [100],
                    barWidth: 12,
                    silent: true,
                    itemStyle: {
                        color: this.gradient,
                        opacity: 0.28,
                        borderRadius: 6,
                    },
                    z: 1,
                },
                // Marker pill (current score)
                {
                    type: 'scatter',
                    data: [],
                    symbol: 'roundRect',
                    symbolSize: [18, 6],
                    itemStyle: {
                        color: '#ffffff',
                    },
                    z: 3,
                },
            ],
            graphic: [
                {
                    type: 'text',
                    left: 'center',
                    top: 2,
                    style: {
                        text: 'QoO',
                        fill: muted,
                        fontSize: 10,
                        fontWeight: 600,
                        align: 'center',
                    },
                },
                {
                    type: 'text',
                    left: 'center',
                    bottom: 2,
                    style: {
                        text: '—',
                        fill: muted,
                        fontSize: 13,
                        fontWeight: 700,
                        align: 'center',
                    },
                },
            ],
        };

        this.option && this.chart.setOption(this.option);
        this.chart.hideLoading();
    }

    onThemeChange() {
        try {
            const muted = qooMutedColor();
            this.option.yAxis.axisLabel.color = muted;
            this.option.graphic[0].style.fill = muted;
            this.chart.setOption(this.option);
        } catch (_) {
            // No-op
        }
    }

    update(score0to100) {
        this.chart.hideLoading();
        const muted = qooMutedColor();

        if (score0to100 === null || score0to100 === undefined) {
            this.option.series[1].data = [];
            this.option.graphic[1].style.text = '—';
            this.option.graphic[1].style.fill = muted;
            this.chart.setOption(this.option);
            return;
        }

        const raw = Number(score0to100);
        if (!Number.isFinite(raw) || raw === 255) {
            this.option.series[1].data = [];
            this.option.graphic[1].style.text = '—';
            this.option.graphic[1].style.fill = muted;
            this.chart.setOption(this.option);
            return;
        }

        const clamped = Math.min(100, Math.max(0, raw));
        const color = colorByQoqScore(clamped);
        this.option.series[1].data = [clamped];
        this.option.series[1].itemStyle = { color };
        this.option.graphic[1].style.text = Math.round(clamped).toString();
        this.option.graphic[1].style.fill = color;
        this.chart.setOption(this.option);
    }
}

