const __modules = Object.create(null);
const __commonjs = Object.create(null);
const __cache = Object.create(null);

function __require(path) {
    const init = __modules[path];
    if (!init) return require(path);
    if (__cache[path]) return __cache[path].exports;
    const mod = { exports: {} };
    __cache[path] = mod;
    const commonjs = __commonjs[path];
    if (!commonjs) Object.defineProperty(mod.exports, "__esModule", { value: true });
    try {
        init.call(commonjs ? mod.exports : undefined, mod, mod.exports, __require, __require);
    } catch (error) {
        delete __cache[path];
        throw error;
    }
    return mod.exports;
}

function __export(target, key, get) {
    Object.defineProperty(target, key, { enumerable: true, get });
}
function __reExport(target, source) {
    // Give each lazy getter its own key binding even on Hermes.
    Object.getOwnPropertyNames(source).forEach(key => {
        if (key !== "default" && !Object.prototype.hasOwnProperty.call(target, key)) {
            __export(target, key, () => source[key]);
        }
    });
    return target;
}
function __toESM(mod, node) {
    if (!node && mod && mod.__esModule) return mod;
    const ns = { default: mod };
    return typeof mod === "object" && mod || typeof mod === "function" ? __reExport(ns, mod) : ns;
}
__require.export = __export;
__require.star = __reExport;
__require.esm = __toESM;
__require.dynamic = (path, node) =>
    Promise.resolve().then(() => __toESM(__require(path), node));
