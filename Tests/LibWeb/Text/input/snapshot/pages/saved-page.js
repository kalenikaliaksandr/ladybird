// A page of the snapshot tests says what it shows in up to five functions: beforeSave() starts what has to go on,
// rightBeforeSave() what must not be done yet when the browser is asked to save the page, and afterLoad(), later() and
// evenLater() return what is there once the page was saved and loaded. If something has to happen first, isReadyFor()
// says whether it did: for "save", "later" or "evenLater".
{
    const { stringify } = JSON,
        { entries } = Object,
        wait = setTimeout;
    const nextTurn = () => new Promise(resolve => wait(resolve, 0));
    const readyFor = async step => {
        for (let turn = 0; turn < 3 || (turn < 1000 && window.isReadyFor && !isReadyFor(step)); ++turn)
            await nextTurn();
    };
    const print = (step, value) => {
        if (value === null || typeof value !== "object" || Array.isArray(value))
            return println(`${step}: ${stringify(value)}`);
        for (const [name, part] of entries(value)) println(`${step}, ${name}: ${stringify(part)}`);
    };
    const saveAndLoadPage = async () => {
        const processThatSavesPage = internals.webContentProcessId();
        await new Promise(resolve => {
            // A page that heard of something while it was saved goes on for a moment and is saved again.
            document.onresume = () => {
                if (internals.webContentProcessId() !== processThatSavesPage) resolve();
            };
            internals.unloadAndLoadThroughUIProcess();
        });
        document.onresume = null;
    };
    promiseTest(async () => {
        if (document.readyState !== "complete")
            await new Promise(resolve => addEventListener("load", resolve, { once: true }));
        await readyFor("beforeSave");
        window.beforeSave?.();
        await readyFor("save");
        window.rightBeforeSave?.();
        await saveAndLoadPage();
        if (window.afterLoad) print("afterLoad", afterLoad());
        await readyFor("later");
        if (window.later) print("later", later());
        await readyFor("evenLater");
        if (window.evenLater) print("evenLater", evenLater());
    });
}
