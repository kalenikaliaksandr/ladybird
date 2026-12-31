// A document of another site for a frame. It tells the page nothing, since a page whose frames of other sites send
// messages is not saved. The server says how often it was asked for the document.
async function documentOfAnotherSite(name, delayInMilliseconds) {
    const server = httpTestServer(),
        url = new URL(
            await server.createEcho("GET", `/snapshot/${name}`, {
                status: 200,
                headers: { "Content-Type": "text/html" },
                body: name,
                delay_ms: delayInMilliseconds,
            })
        ),
        countURL = server.recordedRequestCountURL(url);
    url.hostname = "localhost";
    let requests = 0,
        isAsking = false;
    return {
        url: url.href,
        wasRequestedTimes(times) {
            if (requests < times && !isAsking) {
                isAsking = true;
                fetch(countURL)
                    .then(response => response.json())
                    .then(count => {
                        requests = count;
                        isAsking = false;
                    });
            }
            return requests >= times;
        },
    };
}
