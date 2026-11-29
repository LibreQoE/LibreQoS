const LQOS_DARK_PALETTE = [
    '#3b82f6',
    '#00f0ff',
    '#b537f2',
    '#ff2a6d',
    '#ffd60a',
    '#1ef27d',
    '#ff7b00',
    '#60a5fa'
];

const LQOS_LIGHT_PALETTE = [
    '#2563eb',
    '#0891b2',
    '#db2777',
    '#7c3aed',
    '#059669',
    '#d97706',
    '#e11d48',
    '#0284c7'
];

let echartsThemesRegistered = false;

function buildLqosEchartsTheme(isDark) {
    const palette = isDark ? LQOS_DARK_PALETTE : LQOS_LIGHT_PALETTE;
    const text = isDark ? '#e6edf7' : '#162033';
    const muted = isDark ? '#94a3b8' : '#64748b';
    const axisLine = isDark ? '#818cf833' : '#0f172a24';
    const splitLine = isDark ? '#818cf817' : '#0f172a12';
    const pointerLine = isDark ? '#00f0ff80' : '#94a3b899';
    const axisCommon = {
        axisLine: { show: true, lineStyle: { color: axisLine } },
        axisTick: { show: false },
        axisLabel: { color: muted, fontSize: 11 },
        splitLine: { show: true, lineStyle: { color: splitLine } },
        splitArea: { show: false },
    };
    return {
        color: palette,
        backgroundColor: 'transparent',
        textStyle: {
            // translatable: false — "InterVar, -apple-system, BlinkMacSystemFont, sans-serif" is the ECharts font stack, not a label
            fontFamily: 'InterVar, -apple-system, BlinkMacSystemFont, sans-serif',
            color: text,
        },
        title: {
            textStyle: { color: text, fontWeight: 600, fontSize: 13 },
            subtextStyle: { color: muted, fontSize: 11 },
        },
        legend: {
            textStyle: { color: muted, fontSize: 11 },
            icon: 'roundRect',
            itemWidth: 10,
            itemHeight: 6,
            itemGap: 12,
        },
        tooltip: {
            backgroundColor: isDark ? '#0d0f1ff5' : '#fffffff5',
            borderColor: isDark ? '#818cf847' : '#d8e1ec',
            borderWidth: 1,
            textStyle: { color: text, fontSize: 12 },
            axisPointer: {
                lineStyle: { color: pointerLine, width: 1, type: 'dashed' },
                crossStyle: { color: pointerLine, width: 1 },
                label: {
                    backgroundColor: isDark ? '#1e293b' : '#334155',
                    color: '#f8fafc',
                    fontSize: 11,
                },
            },
        },
        categoryAxis: axisCommon,
        valueAxis: axisCommon,
        logAxis: axisCommon,
        timeAxis: axisCommon,
        line: {
            symbolSize: 4,
            lineStyle: { width: 1.75 },
        },
        bar: {
            itemStyle: { borderRadius: [2, 2, 0, 0] },
        },
        pie: {
            label: {
                color: text,
                fontSize: 11,
                textBorderWidth: 0,
                textBorderColor: 'transparent',
                textShadowBlur: 0,
            },
        },
        sankey: {
            label: {
                color: text,
                fontSize: 11,
                textBorderWidth: 0,
                textBorderColor: 'transparent',
                textShadowBlur: 0,
            },
        },
        graph: {
            label: {
                color: text,
                fontSize: 11,
                textBorderWidth: 0,
                textBorderColor: 'transparent',
                textShadowBlur: 0,
            },
        },
    };
}

export function ensureLqosEchartsThemes() {
    if (echartsThemesRegistered) return;
    if (typeof echarts === "undefined" || typeof echarts.registerTheme !== "function") return;
    echarts.registerTheme('lqos-dark', buildLqosEchartsTheme(true));
    echarts.registerTheme('lqos-light', buildLqosEchartsTheme(false));
    echartsThemesRegistered = true;
}

export function getLqosEchartsThemeName(isDark = isDarkMode()) {
    ensureLqosEchartsThemes();
    return isDark ? 'lqos-dark' : 'lqos-light';
}

export function getLqosGraphPalette(isDark = isDarkMode()) {
    return (isDark ? LQOS_DARK_PALETTE : LQOS_LIGHT_PALETTE).slice();
}

function getSavedTheme() {
    const currentTheme = localStorage.getItem('theme');
    if (currentTheme === 'dark' || currentTheme === 'light') {
        return currentTheme;
    }
    return null;
}

function getEffectiveTheme() {
    return getSavedTheme() || 'dark';
}

function setGraphPalette(theme) {
    window.graphPalette = getLqosGraphPalette(theme === 'dark');
}

function applyTheme(theme, darkModeSwitch) {
    const isDark = theme === 'dark';

    if (darkModeSwitch) {
        darkModeSwitch.checked = isDark;
    }

    document.body.classList.toggle('dark-mode', isDark);
    document.documentElement.setAttribute('data-bs-theme', isDark ? 'dark' : 'light');
    setGraphPalette(theme);
}

function reinitializeGraphs(theme) {
    if (window.graphList === undefined) {
        return;
    }

    const next = [];
    window.graphList.forEach((graph) => {
        if (!graph || !graph.dom) return;
        if (typeof graph.dom.isConnected === "boolean" && !graph.dom.isConnected) {
            // Drop charts whose DOM has been removed (e.g. closed zoom overlay).
            try {
                if (graph.chart && graph.chart.dispose) {
                    graph.chart.dispose();
                }
            } catch (_) {}
            return;
        }

        // Defensive: dispose any existing instance before re-init.
        try {
            if (graph.chart && graph.chart.dispose) {
                graph.chart.dispose();
            } else if (typeof echarts !== "undefined" && echarts.getInstanceByDom) {
                const existing = echarts.getInstanceByDom(graph.dom);
                if (existing) existing.dispose();
            }
        } catch (_) {}

        if (typeof echarts === "undefined" || !echarts.init) {
            return;
        }
        graph.chart = echarts.init(graph.dom, getLqosEchartsThemeName(theme === 'dark'));
        graph.chart.setOption(graph.option);
        if (graph.onThemeChange) {
            graph.onThemeChange();
        }
        next.push(graph);
    });
    window.graphList = next;
}

export function initDayNightMode() {
    applyTheme(getEffectiveTheme(), document.getElementById('darkModeSwitch'));

    document.addEventListener('DOMContentLoaded', () => {
        const darkModeSwitch = document.getElementById('darkModeSwitch');
        applyTheme(getEffectiveTheme(), darkModeSwitch);

        darkModeSwitch.addEventListener('change', () => {
            const theme = darkModeSwitch.checked ? 'dark' : 'light';
            localStorage.setItem('theme', theme);
            applyTheme(theme, darkModeSwitch);
            reinitializeGraphs(theme);
        });
    });
}

export function isDarkMode() {
    return getEffectiveTheme() === 'dark';
}
