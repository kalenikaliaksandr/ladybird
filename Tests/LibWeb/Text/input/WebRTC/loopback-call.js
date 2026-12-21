// Connects two peer connections of this page, which candidates that name addresses let without multicast DNS. A
// connection decides that when it is made, so the microphone permission has to come first.
function connectCandidates(caller, callee) {
    caller.onicecandidate = event => event.candidate && callee.addIceCandidate(event.candidate).catch(() => {});
    callee.onicecandidate = event => event.candidate && caller.addIceCandidate(event.candidate).catch(() => {});
}

async function negotiate(caller, callee) {
    await caller.setLocalDescription(await caller.createOffer());
    await callee.setRemoteDescription(caller.localDescription);
    await callee.setLocalDescription(await callee.createAnswer());
    await caller.setRemoteDescription(callee.localDescription);
}

async function packetsReceived(connection, kind) {
    for (const entry of (await connection.getStats()).values()) {
        if (entry.type === "inbound-rtp" && entry.kind === kind) return entry.packetsReceived ?? 0;
    }
    return 0;
}

async function packetsArrive(connection, kind) {
    const start = await packetsReceived(connection, kind);
    for (let attempt = 0; attempt < 100; ++attempt) {
        await new Promise(resolve => setTimeout(resolve, 50));
        if ((await packetsReceived(connection, kind)) > start) return true;
    }
    return false;
}

function blockMainThread(milliseconds) {
    const end = performance.now() + milliseconds;
    while (performance.now() < end) {}
}

// The statistics are asked for before the page lets go of anything it held up.
async function packetsReceivedWhileMainThreadIsBlocked(connection) {
    const audioBefore = await packetsReceived(connection, "audio");
    const videoBefore = await packetsReceived(connection, "video");
    blockMainThread(1500);
    const statistics = connection.getStats();
    const received = { audio: 0, video: 0 };
    for (const entry of (await statistics).values()) {
        if (entry.type === "inbound-rtp") received[entry.kind] = entry.packetsReceived ?? 0;
    }
    return { audio: received.audio - audioBefore, video: received.video - videoBefore };
}
