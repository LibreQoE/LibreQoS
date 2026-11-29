// Pure CAKE history-window helpers. Kept separate from `cake_history.js` so
// Node tests can import the 3-minute window arithmetic without the ECharts /
// extensionless-import stack that module carries.

export const CAKE_CHART_WINDOW_SECONDS = 180;

export function cakeHistoryWindow(msg, windowSize = CAKE_CHART_WINDOW_SECONDS) {
    if (!msg || !Array.isArray(msg.history) || msg.history.length === 0) {
        return new Array(windowSize).fill(null);
    }

    const historySize = msg.history.length;
    const historyHead = Number.isFinite(msg.history_head) ? msg.history_head : 0;
    const ordered = [];

    for (let i = historyHead; i < historySize; i++) {
        ordered.push(msg.history[i]);
    }
    for (let i = 0; i < historyHead; i++) {
        ordered.push(msg.history[i]);
    }

    const available = ordered.slice(-Math.min(windowSize, ordered.length));
    if (available.length >= windowSize) {
        return available;
    }

    return new Array(windowSize - available.length).fill(null).concat(available);
}
