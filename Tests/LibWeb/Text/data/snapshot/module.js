export let count = 0;
export function increment() {
    return ++count;
}
export const address = import.meta.url.split("/").pop();
globalThis.moduleRuns = (globalThis.moduleRuns || 0) + 1;
