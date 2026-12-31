const startedAt = performance.timeOrigin;
let sum = 0;
let ticks = 0;
let atNextTick;
setInterval(() => {
    ++ticks;
    atNextTick?.();
    atNextTick = null;
}, 1);
onmessage = ({ data: { number, port } }) => {
    if (port) {
        port.onmessage = ({ data }) => (atNextTick = () => port.postMessage(`heard ${data}`));
        return;
    }
    sum += number;
    postMessage({ number, sum, ticks, startedAt, name });
};
