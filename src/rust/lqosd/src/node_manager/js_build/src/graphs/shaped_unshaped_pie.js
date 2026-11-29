import {DashboardGraph} from "./dashboard_graph";
import {pulsePalette} from "./live_traffic_pulse_canvas";
import {t} from "../i18n/index.js";

export class ShapedUnshapedPie extends DashboardGraph {
    constructor(id) {
        super(id);
        const p = pulsePalette();
        this.option = {
            color: [p.unmapped, p.mapped],
            legend: {
                bottom: 2,
                left: 'center',
            },
            series: [
                {
                    type: 'pie',
                    radius: ['48%', '70%'],
                    center: ['50%', '44%'],
                    padAngle: 2,
                    itemStyle: {
                        borderRadius: 4,
                    },
                    label: {
                        show: false,
                    },
                    labelLine: {
                        show: false,
                    },
                    data: [
                        { name: t("graph.pie.unmapped"), value: 0 },
                        { name: t("graph.pie.mapped"), value: 0 },
                    ],
                }
            ],
            tooltip: {
                trigger: 'item',
                formatter: '{b}: {d}%',
            },
        }
        this.option && this.chart.setOption(this.option);
    }

    onThemeChange() {
        super.onThemeChange();
        const p = pulsePalette();
        this.option.color = [p.unmapped, p.mapped];
        this.chart.setOption(this.option);
    }

    update(shaped, unshaped) {
        this.chart.hideLoading();
        this.option.series[0].data[1].value = shaped;
        this.option.series[0].data[0].value = unshaped - shaped;
        this.chart.setOption(this.option);
    }
}
