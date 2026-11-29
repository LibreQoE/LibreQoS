import {DashboardGraph} from "./dashboard_graph";
import {scaleNumber, toNumber} from "../lq_js_common/helpers/scaling";
import {t} from "../i18n/index.js";

function gaugeTheme() {
    const dark = typeof document === "undefined"
        || document.documentElement.getAttribute("data-bs-theme") !== "light";
    const downColor = (typeof window !== "undefined" && window.graphPalette?.[0]) || "#2f8bff";
    const upColor = (typeof window !== "undefined" && window.graphPalette?.[1]) || "#00e5ff";
    return {
        dark,
        downColor,
        upColor,
        muted: dark ? "#94a3b8" : "#64748b",
        tick: dark ? "#94a3b852" : "#47556947",
        split: dark ? "#94a3b88c" : "#4755697a",
        hubFill: dark ? "#101624" : "#ffffff",
        hubBorder: dark ? "#475569" : "#94a3b8",
    };
}

const NEEDLE_ICON = "path://M-1.8,0 L0,-100 L1.8,0 Z";

export class BitsPerSecondGauge extends DashboardGraph {
    constructor(id, thresholdLabel = t("graph.gauge.plan")) {
        super(id);
        this.thresholdLabel = thresholdLabel;
        const theme = gaugeTheme();
        this.option = {
            graphic: [
                {
                    type: 'text',
                    left: 'center',
                    top: '2%',
                    style: {
                        text: this.thresholdLabel,
                        fill: theme.muted,
                        fontSize: 10,
                        fontWeight: 600,
                        align: 'center'
                    }
                }
            ],
            series: [
                {
                    type: 'gauge',
                    center: ['50%', '50%'],
                    radius: '80%',
                    startAngle: 220,
                    endAngle: -40,
                    splitNumber: 2,
                    z: 3, // Render Download above Upload
                    axisLine: {
                        roundCap: true,
                        lineStyle: {
                            width: 9,
                            color: [
                                [0.5, '#1ef27d'],
                                [0.75, '#ffd60a'],
                                [1, '#ff2a6d']
                            ]
                        }
                    },
                    pointer: {
                        icon: NEEDLE_ICON,
                        itemStyle: {
                            color: theme.downColor
                        },
                        width: 5,
                        length: '86%',
                        offsetCenter: [0, '0%']
                    },
                    anchor: {
                        show: true,
                        showAbove: true,
                        size: 9,
                        itemStyle: {
                            color: theme.hubFill,
                            borderWidth: 2,
                            borderColor: theme.hubBorder
                        }
                    },
                    axisTick: {
                        distance: 4,
                        length: 4,
                        splitNumber: 4,
                        lineStyle: {
                            color: theme.tick,
                            width: 1
                        }
                    },
                    splitLine: {
                        distance: 2,
                        length: 8,
                        lineStyle: {
                            color: theme.split,
                            width: 2
                        }
                    },
                    axisLabel: {
                        show: false
                    },
                    detail: {
                        valueAnimation: true,
                        formatter: (value) => { return scaleNumber(value); },
                        color: theme.downColor,
                        fontSize: 13,
                        fontWeight: 700,
                    },
                    title: {
                        fontSize: 10,
                        fontWeight: 600,
                        color: theme.muted,
                    },
                    data: [
                        {
                            name: "DOWN",
                            value: 0,
                            title: { offsetCenter: ['-40%', '78%'] },
                            detail: { offsetCenter: ['-40%', '96%'] },
                        }
                    ]
                },
                {
                    type: 'gauge',
                    center: ['50%', '50%'],
                    radius: '80%',
                    startAngle: 220,
                    endAngle: -40,
                    splitNumber: 2,
                    z: 2,
                    axisLine: { show: false },
                    axisTick: { show: false },
                    splitLine: { show: false },
                    axisLabel: { show: false },
                    pointer: {
                        icon: NEEDLE_ICON,
                        itemStyle: {
                            color: theme.upColor,
                        },
                        length: '83%',
                        width: 4,
                        offsetCenter: [0, '0%']
                    },
                    detail: {
                        valueAnimation: true,
                        formatter: (value) => { return scaleNumber(value); },
                        color: theme.upColor,
                        fontSize: 13,
                        fontWeight: 700,
                    },
                    title: {
                        fontSize: 10,
                        fontWeight: 600,
                        color: theme.muted,
                    },
                    data: [
                        {
                            name: "UP",
                            value: 0,
                            title: { offsetCenter: ['40%', '78%'] },
                            detail: { offsetCenter: ['40%', '96%'] },
                        },
                    ]
                },
            ]
        };
        this.option && this.chart.setOption(this.option);
    }

    onThemeChange() {
        try {
            const theme = gaugeTheme();

            // Download (series 0)
            this.option.series[0].pointer.itemStyle.color = theme.downColor;
            this.option.series[0].detail.color = theme.downColor;
            this.option.series[0].title.color = theme.muted;
            this.option.series[0].anchor.itemStyle.color = theme.hubFill;
            this.option.series[0].anchor.itemStyle.borderColor = theme.hubBorder;
            this.option.series[0].axisTick.lineStyle.color = theme.tick;
            this.option.series[0].splitLine.lineStyle.color = theme.split;

            // Upload (series 1)
            this.option.series[1].pointer.itemStyle.color = theme.upColor;
            this.option.series[1].detail.color = theme.upColor;
            this.option.series[1].title.color = theme.muted;

            if (!this.option.graphic) this.option.graphic = [];
            if (this.option.graphic.length > 0 && this.option.graphic[0].type === 'text') {
                this.option.graphic[0].style.fill = theme.muted;
                this.option.graphic[0].style.text = this.thresholdLabel || t("graph.gauge.plan");
            }

            this.chart.setOption(this.option);
        } catch (_) {
            // No-op on any unexpected structure
        }
    }

    update(download, upload, max_down, max_up) {
        this.chart.hideLoading();
        download = toNumber(download, 0);
        upload = toNumber(upload, 0);
        max_down = toNumber(max_down, 0);
        max_up = toNumber(max_up, 0);

        this.option.series[0].data[0].value = download;
        this.option.series[1].data[0].value = upload;
        this.option.series[0].min = 0;
        this.option.series[0].max = (max_down * 2) * 1000000; // 2x plan speed
        this.option.series[1].min = 0;
        this.option.series[1].max = (max_up * 2) * 1000000; // 2x plan speed
        this.chart.setOption(this.option);
    }
}
