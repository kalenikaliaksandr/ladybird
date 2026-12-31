// The objects that attributes of the global scope of a worker give are keys of a WeakMap, and every second one gets a
// property.
const MARK = Symbol("mark"),
    byObject = new WeakMap(),
    ways = [],
    skipped = new Set(["self", "languages", "MARK", "ways", "skipped", "fonts"]);
const follow = way => way.reduce((object, step) => object[step], self);
const namesOfGetters = object => {
    const names = new Set();
    for (let at = object; at && at !== Object.prototype; at = Object.getPrototypeOf(at))
        for (const [name, { get }] of Object.entries(Object.getOwnPropertyDescriptors(at))) if (get) names.add(name);
    return names;
};
function findObjects(object, way, depth) {
    for (const name of namesOfGetters(object)) {
        if (skipped.has(name) || name.startsWith("on")) continue;
        let value;
        try {
            value = object[name];
            if (typeof value !== "object" || value === null || value !== object[name]) continue;
        } catch {
            continue;
        }
        if (value instanceof Promise || value === self || byObject.has(value)) continue;
        const next = [...way, name];
        byObject.set(value, next.join(" "));
        if (ways.length % 2) value[MARK] = next.join(" ");
        ways.push(next);
        if (depth) findObjects(value, next, depth - 1);
    }
}
onmessage = ({ data }) => {
    if (data === "find") {
        findObjects(self, [], 3);
        return postMessage({ foundMany: ways.length > 10 });
    }
    const isLost = (way, index) => {
        const object = follow(way),
            name = way.join(" ");
        return byObject.get(object) !== name || (index % 2 && object[MARK] !== name);
    };
    postMessage({ foundMany: ways.length > 10, lost: ways.filter(isLost).map(way => way.join(" ")) });
};
