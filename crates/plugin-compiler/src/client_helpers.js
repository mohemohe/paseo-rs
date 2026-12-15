// Oxc runtime calling conventions. These functions are shared across modules.
const __helpers = {
    asyncToGenerator(make) {
        return function(...args) {
            return new Promise((resolve, reject) => {
                const iterator = make.apply(this, args);
                function step(method, arg) {
                    try {
                        const { done, value } = iterator[method](arg);
                        if (done) resolve(value);
                        else Promise.resolve(value).then(
                            result => step("next", result),
                            error => step("throw", error)
                        );
                    } catch (error) {
                        reject(error);
                    }
                }
                step("next");
            });
        };
    },
    asyncIterator(source) {
        if (source[Symbol.asyncIterator]) return source[Symbol.asyncIterator]();
        const inner = source[Symbol.iterator]();
        const iterator = {};
        for (const method of ["next", "throw", "return"]) {
            if (inner[method]) iterator[method] = arg => {
                const { done, value } = inner[method](arg);
                return Promise.resolve(value).then(value => ({ done, value }));
            };
        }
        return iterator;
    },
    awaitAsyncGenerator(value) {
        return { tag: __helpers, value };
    },
    // A synchronous yield* needs two steps per delegated operation. First
    // suspend until the result arrives, then hand it back to yield*.
    asyncGeneratorDelegate(inner) {
        let pending = false;
        const iterator = { [Symbol.iterator]() { return this; } };
        for (const method of ["next", "throw", "return"]) {
            if (inner[method]) iterator[method] = arg => {
                if (pending) {
                    pending = false;
                    if (method === "throw") throw arg;
                    return arg;
                }
                pending = true;
                return { done: false, value: __helpers.awaitAsyncGenerator(inner[method](arg)) };
            };
        }
        return iterator;
    },
    wrapAsyncGenerator(make) {
        return function(...args) {
            const inner = make.apply(this, args);
            function step(method, arg) {
                const { done, value } = inner[method](arg);
                if (!done && value && value.tag === __helpers) {
                    return Promise.resolve(value.value).then(
                        result => step("next", result),
                        error => step("throw", error)
                    );
                }
                return Promise.resolve(value).then(value => ({ done, value }),
                    error => done ? Promise.reject(error) : step("throw", error));
            }
            let tail = Promise.resolve();
            const iterator = { [Symbol.asyncIterator]() { return this; } };
            for (const method of ["next", "throw", "return"]) {
                iterator[method] = arg => {
                    const result = tail.then(() => step(method, arg));
                    tail = result.then(() => {}, () => {});
                    return result;
                };
            }
            return iterator;
        };
    },
    classPrivateFieldInitSpec(receiver, field, value) {
        if (field.has(receiver)) throw new TypeError("Duplicate private field");
        field.set(receiver, value);
    },
    classPrivateMethodInitSpec(receiver, brand) {
        if (brand.has(receiver)) throw new TypeError("Duplicate private method");
        brand.add(receiver);
    },
    assertClassBrand(brand, receiver, value) {
        if (typeof brand === "function" ? brand !== receiver : !brand.has(receiver))
            throw new TypeError("Invalid private member access");
        return arguments.length === 3 ? value : receiver;
    },
    classPrivateFieldGet2(field, receiver) {
        return field.get(__helpers.assertClassBrand(field, receiver));
    },
    classPrivateFieldSet2(field, receiver, value) {
        field.set(__helpers.assertClassBrand(field, receiver), value);
        return value;
    },
    checkInRHS(value) {
        if (Object(value) !== value) throw new TypeError("Expected an object");
        return value;
    },
    toSetter(set, args, receiver) {
        return { set _(value) { set.apply(receiver, [...args, value]); } };
    },
};
