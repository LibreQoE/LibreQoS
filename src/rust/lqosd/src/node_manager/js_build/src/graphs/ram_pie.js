import {DashboardGraph} from "./dashboard_graph";
import {t} from "../i18n/index.js";

export class RamPie extends DashboardGraph {
    constructor(id) {
        super(id);
        this.option = {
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
                        { name: t("graph.pie.free"), value: 0 },
                        { name: t("graph.pie.used"), value: 0 }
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

    update(free, used) {
        this.chart.hideLoading();
        this.option.series[0].data[0].value = free;
        this.option.series[0].data[1].value = used;
        this.chart.setOption(this.option);
    }
}