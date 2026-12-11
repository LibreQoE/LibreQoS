import {enableTooltipsWithin} from "./tooltips.js";

export function heading5Icon(icon, text) {
    let h5 = document.createElement("h5");
    h5.innerHTML = "<i class='fa fa-" + icon + "'></i> " + text;
    return h5;
}

export function enableTooltips() {
    enableTooltipsWithin(document);
}
