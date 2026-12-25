// What plugins use of `Intl`, in English and Japanese. Boa has none without its locale data.
// `dates` is what locale.js returns, and `native` the formats that i18next messages share.
(dates, native) => {
    const { language, formatDate, tag } = dates;
    const MARKED = /\u0001(\w+)\u0002([^\u0003]*)\u0003/g;
    const mark = (type, value) => (value === "" ? "" : `\u0001${type}\u0002${value}\u0003`);
    const plain = (text) => text.replace(MARKED, "$2");
    const partsOf = (text) => {
        const parts = [];
        let last = 0;
        for (const found of text.matchAll(MARKED)) {
            if (found.index > last) parts.push({ type: "literal", value: text.slice(last, found.index) });
            parts.push({ type: found[1], value: found[2] });
            last = found.index + found[0].length;
        }
        if (last < text.length) parts.push({ type: "literal", value: text.slice(last) });
        return parts;
    };
    const japanese = (to) => to === "ja";

    // Numbers

    // How a unit is written, with `#` for the number: in English short (one and more), narrow and
    // long (one and more), then in Japanese short, narrow and long.
    const UNITS = {
        acre: "# ac|# ac|#ac|# acre|# acres|# ac|#ac|# エーカー",
        bit: "# bit|# bit|#bit|# bit|# bits|# bit|#b|# ビット",
        byte: "# byte|# byte|#B|# byte|# bytes|# byte|#B|# バイト",
        celsius: "#°C|#°C|#°C|# degree Celsius|# degrees Celsius|#°C|#°C|摂氏 # 度",
        centimeter: "# cm|# cm|#cm|# centimeter|# centimeters|# cm|#cm|# センチメートル",
        day: "# day|# days|#d|# day|# days|# 日|#d|# 日",
        degree: "# deg|# deg|#°|# degree|# degrees|# 度|#°|# 度",
        fahrenheit: "#°F|#°F|#°|# degree Fahrenheit|# degrees Fahrenheit|#°F|#°F|華氏 # 度",
        "fluid-ounce": "# fl oz|# fl oz|#fl oz|# fluid ounce|# fluid ounces|# fl oz|#fl oz|# 液量オンス",
        foot: "# ft|# ft|#′|# foot|# feet|# ft|#′|# フィート",
        gallon: "# gal|# gal|#gal|# gallon|# gallons|# gal|#gal|# ガロン",
        gigabit: "# Gb|# Gb|#Gb|# gigabit|# gigabits|# Gb|#Gb|# ギガビット",
        gigabyte: "# GB|# GB|#GB|# gigabyte|# gigabytes|# GB|#GB|# ギガバイト",
        gram: "# g|# g|#g|# gram|# grams|# g|#g|# グラム",
        hectare: "# ha|# ha|#ha|# hectare|# hectares|# ha|#ha|# ヘクタール",
        hour: "# hr|# hr|#h|# hour|# hours|# 時間|#h|# 時間",
        inch: "# in|# in|#″|# inch|# inches|# in|#″|# インチ",
        kilobit: "# kb|# kb|#kb|# kilobit|# kilobits|# kb|#kb|# キロビット",
        kilobyte: "# kB|# kB|#kB|# kilobyte|# kilobytes|# KB|#KB|# キロバイト",
        kilogram: "# kg|# kg|#kg|# kilogram|# kilograms|# kg|#kg|# キログラム",
        kilometer: "# km|# km|#km|# kilometer|# kilometers|# km|#km|# キロメートル",
        "kilometer-per-hour": "# km/h|# km/h|#km/h|# kilometer per hour|# kilometers per hour|# km/h|#km/h|時速 # キロメートル",
        liter: "# L|# L|#L|# liter|# liters|# L|#L|# リットル",
        megabit: "# Mb|# Mb|#Mb|# megabit|# megabits|# Mb|#Mb|# メガビット",
        megabyte: "# MB|# MB|#MB|# megabyte|# megabytes|# MB|#MB|# メガバイト",
        meter: "# m|# m|#m|# meter|# meters|# m|#m|# メートル",
        "meter-per-second": "# m/s|# m/s|#m/s|# meter per second|# meters per second|# m/s|#m/s|秒速 # メートル",
        microsecond: "# μs|# μs|#μs|# microsecond|# microseconds|# μs|#μs|# マイクロ秒",
        mile: "# mi|# mi|#mi|# mile|# miles|# mi|#mi|# マイル",
        "mile-per-hour": "# mph|# mph|#mph|# mile per hour|# miles per hour|# mph|#mi/h|時速 # マイル",
        "mile-scandinavian": "# smi|# smi|#smi|# mile-scandinavian|# miles-scandinavian|# smi|#smi|# スカンジナビアマイル",
        milliliter: "# mL|# mL|#mL|# milliliter|# milliliters|# ml|#ml|# ミリリットル",
        millimeter: "# mm|# mm|#mm|# millimeter|# millimeters|# mm|#mm|# ミリメートル",
        millisecond: "# ms|# ms|#ms|# millisecond|# milliseconds|# ms|#ms|# ミリ秒",
        minute: "# min|# min|#m|# minute|# minutes|# 分|#m|# 分",
        month: "# mth|# mths|#m|# month|# months|# か月|#m|# か月",
        nanosecond: "# ns|# ns|#ns|# nanosecond|# nanoseconds|# ns|#ns|# ナノ秒",
        ounce: "# oz|# oz|#oz|# ounce|# ounces|# oz|#oz|# オンス",
        percent: "#%|#%|#%|# percent|# percent|#%|#%|# パーセント",
        petabyte: "# PB|# PB|#PB|# petabyte|# petabytes|# PB|#PB|# ペタバイト",
        pound: "# lb|# lb|##|# pound|# pounds|# lb|#lb|# ポンド",
        second: "# sec|# sec|#s|# second|# seconds|# 秒|#s|# 秒",
        stone: "# st|# st|#st|# stone|# stones|# st|#st|# ストーン",
        terabit: "# Tb|# Tb|#Tb|# terabit|# terabits|# Tb|#Tb|# テラビット",
        terabyte: "# TB|# TB|#TB|# terabyte|# terabytes|# TB|#TB|# テラバイト",
        week: "# wk|# wks|#w|# week|# weeks|# 週間|#w|# 週間",
        yard: "# yd|# yd|#yd|# yard|# yards|# yd|#yd|# ヤード",
        year: "# yr|# yrs|#y|# year|# years|# 年|#y|# 年",
    };
    // The units a rate is by, in English short and narrow, and in Japanese.
    const RATES = {
        second: ["s", "秒"], minute: ["min", "分"], hour: ["h", "時間"], day: ["d", "日"],
        week: ["w", "週間"], month: ["m", "か月"], year: ["y", "年"],
    };
    // The names of a currency in English (one and more) and in Japanese.
    const CURRENCIES = {
        AUD: "Australian dollars|Australian dollars|オーストラリア ドル",
        BRL: "Brazilian reals|Brazilian reals|ブラジル レアル",
        CAD: "Canadian dollars|Canadian dollars|カナダ ドル",
        CHF: "Swiss francs|Swiss francs|スイス フラン",
        CNY: "Chinese yuan|Chinese yuan|中国人民元",
        EUR: "euros|euros|ユーロ",
        GBP: "British pounds|British pounds|英国ポンド",
        HKD: "Hong Kong dollars|Hong Kong dollars|香港ドル",
        INR: "Indian rupees|Indian rupees|インド ルピー",
        JPY: "Japanese yen|Japanese yen|円",
        KRW: "South Korean won|South Korean won|韓国ウォン",
        MXN: "Mexican pesos|Mexican pesos|メキシコ ペソ",
        NZD: "New Zealand dollars|New Zealand dollars|ニュージーランド ドル",
        SEK: "Swedish kronor|Swedish kronor|スウェーデン クローナ",
        SGD: "Singapore dollars|Singapore dollars|シンガポール ドル",
        TWD: "New Taiwan dollars|New Taiwan dollars|新台湾ドル",
        USD: "US dollars|US dollars|米ドル",
        VND: "Vietnamese dong|Vietnamese dong|ベトナム ドン",
    };
    const COMPACT = {
        en: [[1e12, "T", " trillion"], [1e9, "B", " billion"], [1e6, "M", " million"], [1e3, "K", " thousand"]],
        ja: [[1e16, "京", "京"], [1e12, "兆", "兆"], [1e8, "億", "億"], [1e4, "万", "万"]],
    };

    const digitsOf = (options, name, fallback, least, most) => {
        const value = options[name];
        if (value === undefined) return fallback;
        const digits = Math.floor(Number(value));
        if (!(digits >= least && digits <= most)) throw new RangeError(`${name} value is out of range.`);
        return digits;
    };

    const resolveNumber = (locales, input) => {
        const options = Object(input ?? {});
        const to = language(locales);
        const pick = (name, values, fallback) => {
            const value = options[name] === undefined ? fallback : String(options[name]);
            if (value !== undefined && !values.includes(value))
                throw new RangeError(`Value ${value} out of range for Intl.NumberFormat options property ${name}`);
            return value;
        };
        const style = pick("style", ["decimal", "percent", "currency", "unit"], "decimal");
        const resolved = { locale: tag(locales), numberingSystem: "latn", style };
        if (style === "currency") {
            if (options.currency === undefined) throw new TypeError("Currency code is required with currency style.");
            const code = String(options.currency).toUpperCase();
            if (!/^[A-Z]{3}$/.test(code)) throw new RangeError(`Invalid currency code : ${options.currency}`);
            resolved.currency = code;
            resolved.currencyDisplay = pick("currencyDisplay", ["code", "symbol", "narrowSymbol", "name"], "symbol");
            resolved.currencySign = pick("currencySign", ["standard", "accounting"], "standard");
        }
        if (style === "unit") {
            if (options.unit === undefined) throw new TypeError("Unit is required with unit style.");
            const unit = String(options.unit);
            const [name, per, ...more] = unit.split("-per-");
            const known = Object.hasOwn(UNITS, unit)
                || (Object.hasOwn(UNITS, name) && Object.hasOwn(RATES, per ?? "") && !more.length);
            if (!known)
                throw new RangeError(`Invalid unit argument for Intl.NumberFormat() '${unit}'`);
            resolved.unit = unit;
            resolved.unitDisplay = pick("unitDisplay", ["short", "narrow", "long"], "short");
        }
        const notation = pick("notation", ["standard", "scientific", "engineering", "compact"], "standard");
        const compact = notation === "compact";
        resolved.minimumIntegerDigits = digitsOf(options, "minimumIntegerDigits", 1, 1, 21);
        const significant = options.minimumSignificantDigits !== undefined || options.maximumSignificantDigits !== undefined;
        if (significant) {
            const least = digitsOf(options, "minimumSignificantDigits", 1, 1, 21);
            resolved.minimumSignificantDigits = least;
            resolved.maximumSignificantDigits = digitsOf(options, "maximumSignificantDigits", 21, least, 21);
        } else {
            const places = style === "currency" && !compact ? native.currency(resolved.currency, false)[1] : 0;
            const top = style === "currency" && !compact ? places : style === "percent" || compact ? 0 : 3;
            let least = digitsOf(options, "minimumFractionDigits", undefined, 0, 100);
            let most = digitsOf(options, "maximumFractionDigits", undefined, 0, 100);
            // A short number keeps two digits unless it is told how many.
            resolved.rounded = compact && least === undefined && most === undefined;
            if (least !== undefined && most !== undefined && least > most)
                throw new RangeError("maximumFractionDigits value is out of range.");
            least ??= Math.min(places, most ?? places);
            most ??= Math.max(top, least);
            resolved.minimumFractionDigits = least;
            resolved.maximumFractionDigits = most;
        }
        const grouping = options.useGrouping;
        resolved.useGrouping = grouping === false || grouping === "false" ? false
            : grouping === undefined ? (compact ? "min2" : "auto")
            : grouping === true ? "always" : grouping === "true" ? (compact ? "min2" : "auto") : String(grouping);
        resolved.notation = notation;
        if (compact) resolved.compactDisplay = pick("compactDisplay", ["short", "long"], "short");
        resolved.signDisplay = pick("signDisplay", ["auto", "never", "always", "exceptZero", "negative"], "auto");
        resolved.roundingMode = pick("roundingMode", ["ceil", "floor", "expand", "trunc", "halfCeil", "halfFloor", "halfExpand", "halfTrunc", "halfEven"], "halfExpand");
        resolved.trailingZeroDisplay = pick("trailingZeroDisplay", ["auto", "stripIfInteger"], "auto");
        return [resolved, to];
    };

    // The mode that rounds a number the same way once its sign is gone.
    const unsigned = (mode, negative) => ({
        ceil: negative ? "trunc" : "expand", floor: negative ? "expand" : "trunc",
        halfCeil: negative ? "halfTrunc" : "halfExpand", halfFloor: negative ? "halfExpand" : "halfTrunc",
    })[mode] ?? mode ?? "halfExpand";

    // The digits of a number without its sign, rounded as `options` say.
    const decimal = (number, options, negative = false) => {
        const mode = unsigned(options.roundingMode, negative);
        let text;
        const significant = options.maximumSignificantDigits ?? (options.rounded ? 2 : undefined);
        if (significant === undefined) {
            text = native.decimal(number, options.minimumFractionDigits, options.maximumFractionDigits, mode);
        } else {
            const whole = number < 1 ? (number ? -Math.floor(Math.log10(number)) - 1 : -1) : -String(BigInt(Math.trunc(number))).length;
            const places = significant + whole;
            const least = options.minimumSignificantDigits ? Math.max(0, options.minimumSignificantDigits + whole) : 0;
            if (places >= 0) text = native.decimal(number, least, places, mode);
            // Rounds away the last digits before the point too, but not of a short number.
            else if (options.rounded) text = native.decimal(number, 0, 0, mode);
            else text = native.decimal(Number(native.decimal(number / 10 ** -places, 0, 0, mode).replaceAll(",", "")) * 10 ** -places, 0, 0);
        }
        if (options.trailingZeroDisplay === "stripIfInteger") text = text.replace(/\.0+$/, "");
        return text;
    };

    // A BigInt may have more digits than a number holds.
    const wholeText = (value, options) => {
        const digits = native.whole(String((value < 0n ? -value : value) * (options.style === "percent" ? 100n : 1n)));
        const zeros = options.trailingZeroDisplay === "stripIfInteger" ? 0 : options.minimumFractionDigits;
        return zeros ? `${digits}.${"0".repeat(zeros)}` : digits;
    };

    const digitParts = (text, options) => {
        let [whole, fraction] = text.replaceAll(",", "").split(".");
        whole = whole.padStart(options.minimumIntegerDigits, "0");
        const { useGrouping } = options;
        const groups = useGrouping !== false && whole.length > (useGrouping === "min2" ? 4 : 3)
            ? whole.replace(/\B(?=(\d{3})+$)/g, ",").split(",") : [whole];
        return groups.map((group) => mark("integer", group)).join(mark("group", ","))
            + (fraction ? mark("decimal", ".") + mark("fraction", fraction) : "");
    };

    const unitText = (options, to, one) => {
        const at = ["short", "narrow", "long"].indexOf(options.unitDisplay);
        const write = (unit, one) => UNITS[unit].split("|")[japanese(to) ? 5 + at : [one ? 0 : 1, 2, one ? 3 : 4][at]];
        if (Object.hasOwn(UNITS, options.unit)) return write(options.unit, one);
        const [unit, per] = options.unit.split("-per-");
        if (japanese(to)) return `${write(unit)}/${RATES[per][1]}`;
        return write(unit, one) + (at === 2 ? ` per ${per}` : `/${RATES[per][0]}`);
    };

    // The number with its parts marked.
    const writeNumber = (value, options, to) => {
        const big = typeof value === "bigint";
        let number = big ? Number(value) : Number(value);
        const negative = number < 0 || Object.is(number, -0);
        number = Math.abs(number);
        let text, amount, suffix = "";
        if (Number.isNaN(number)) text = mark("nan", "NaN");
        else {
            if (options.style === "percent") number = native.percent(number);
            if (number === Infinity) text = mark("infinity", "∞");
            else if (options.notation === "compact") {
                const steps = COMPACT[japanese(to) ? "ja" : "en"];
                let index = steps.findIndex(([size]) => number >= size);
                const short = (at) => decimal(number / (steps[at]?.[0] ?? 1), options, negative);
                amount = short(index);
                // 999,999 is a million, not a thousand thousand.
                const next = index < 0 ? steps.length - 1 : index - 1;
                const size = index < 0 ? 1 : steps[index][0];
                if (next >= 0 && Number(amount.replaceAll(",", "")) >= steps[next][0] / size) {
                    index = next;
                    amount = short(index);
                }
                if (index >= 0) {
                    const name = steps[index][options.compactDisplay === "long" ? 2 : 1];
                    suffix = name.startsWith(" ") ? ` ${mark("compact", name.slice(1))}` : mark("compact", name);
                }
            } else if (options.notation !== "standard") {
                let power = number ? Math.floor(Math.log10(number)) : 0;
                if (options.notation === "engineering") power = Math.floor(power / 3) * 3;
                amount = decimal(number / 10 ** power, options, negative);
                suffix = mark("exponentSeparator", "E") + (power < 0 ? mark("exponentMinusSign", "-") : "")
                    + mark("exponentInteger", String(Math.abs(power)));
            } else amount = big ? wholeText(value, options) : decimal(number, options, negative);
            text ??= digitParts(amount, options) + suffix;
        }
        const zero = amount !== undefined && !/[1-9]/.test(amount);
        const { signDisplay } = options;
        const shown = signDisplay === "never" ? ""
            : negative && !(zero && (signDisplay === "exceptZero" || signDisplay === "negative")) ? "-"
            : !negative && (signDisplay === "always" || (signDisplay === "exceptZero" && !zero && !Number.isNaN(number))) ? "+"
            : "";
        let before = shown && mark(shown === "-" ? "minusSign" : "plusSign", shown);
        let after = "";
        if (options.style === "percent") after = mark("percentSign", "%");
        if (options.style === "unit") {
            const written = unitText(options, to, amount === "1" && !suffix);
            const [front, back] = written.split("#").map((side) => {
                const name = side.trim();
                return side.replace(name, () => name && mark(name === "%" ? "percentSign" : "unit", name));
            });
            return front + before + text + back;
        }
        if (options.style === "currency") {
            const { currency, currencyDisplay } = options;
            if (currencyDisplay === "name") {
                const [one, more, name] = CURRENCIES[currency]?.split("|") ?? [];
                if (japanese(to)) return before + text + (name ? "" : " ") + mark("currency", name ?? currency);
                return `${before}${text} ${mark("currency", (amount === "1" ? one : more) ?? currency)}`;
            }
            let symbol = currencyDisplay === "code" ? `${currency}\u00a0` : native.currency(currency, japanese(to))[0];
            if (currencyDisplay === "narrowSymbol") symbol = symbol.replace(/^[A-Z]+(?=[$¥])/, "");
            const code = symbol.replace(/\u00a0$/, "");
            before += mark("currency", code) + (code === symbol ? "" : "\u00a0");
            if (options.currencySign === "accounting" && shown === "-")
                return `(${before.replace(mark("minusSign", "-"), "")}${text})`;
        }
        return before + text + after;
    };

    const intl = {};
    Object.defineProperty(intl, Symbol.toStringTag, { value: "Intl", configurable: true });
    const publish = (name, constructor, members) => {
        for (const [key, value] of Object.entries(members))
            Object.defineProperty(constructor.prototype, key, { value, writable: true, configurable: true });
        Object.defineProperty(constructor.prototype, Symbol.toStringTag, { value: `Intl.${name}`, configurable: true });
        Object.defineProperty(constructor, "supportedLocalesOf", {
            value: (locales) => canonical(locales).filter((locale) => /^(en|ja)(-|$)/.test(locale)),
            writable: true, configurable: true,
        });
        Object.defineProperty(intl, name, { value: constructor, writable: true, configurable: true });
    };
    // `format` and `compare` are taken off their object, as in `list.map(formatter.format)`.
    const bound = (constructor, name, make) => Object.defineProperty(constructor.prototype, name, {
        get() {
            const run = make(this);
            Object.defineProperty(this, name, { value: run, writable: true, configurable: true });
            return run;
        },
        configurable: true,
    });
    const canonical = (locales) => {
        const list = locales === undefined ? [] : typeof locales === "string" ? [locales] : Array.from(locales);
        const found = list.map((locale) => {
            const name = native.canonical(String(locale));
            if (name === undefined) throw new RangeError(`Incorrect locale information provided`);
            return name;
        });
        return [...new Set(found)];
    };
    Object.defineProperty(intl, "getCanonicalLocales", { value: canonical, writable: true, configurable: true });

    const settings = new WeakMap();
    const of = (format) => {
        const found = settings.get(format);
        if (!found) throw new TypeError("Incompatible receiver");
        return found;
    };

    function NumberFormat(locales, options) {
        const self = new.target ? this : Object.create(NumberFormat.prototype);
        settings.set(self, resolveNumber(locales, options));
        return self;
    }
    bound(NumberFormat, "format", (self) => (value) => plain(writeNumber(value, ...of(self))));
    publish("NumberFormat", NumberFormat, {
        formatToParts(value) { return partsOf(writeNumber(value, ...of(this))); },
        formatRange(from, to) {
            const [first, last] = [from, to].map((value) => plain(writeNumber(value, ...of(this))));
            return first === last ? `~${first}` : `${first}${japanese(of(this)[1]) ? " ～ " : "–"}${last}`;
        },
        resolvedOptions() {
            const { rounded, ...options } = of(this)[0];
            if (rounded) Object.assign(options, { minimumSignificantDigits: 1, maximumSignificantDigits: 2 });
            return options;
        },
    });

    // Dates

    const DATE = ["weekday", "year", "month", "day"];
    const TIME = ["dayPeriod", "hour", "minute", "second", "fractionalSecondDigits"];
    const DAY = { year: "numeric", month: "numeric", day: "numeric" };
    function DateTimeFormat(locales, input) {
        const self = new.target ? this : Object.create(DateTimeFormat.prototype);
        const options = { ...input };
        const wanted = [...DATE, ...TIME, "dateStyle", "timeStyle"];
        if (!wanted.some((name) => options[name] !== undefined)) Object.assign(options, DAY);
        const { dateStyle, timeStyle } = options;
        if ((dateStyle ?? timeStyle) !== undefined && [...DATE, ...TIME].some((name) => options[name] !== undefined))
            throw new TypeError("Can't set option when dateStyle or timeStyle is used");
        // Tells of a zone it does not know before it is used.
        formatDate(new Date(0), locales, options);
        settings.set(self, [options, locales]);
        return self;
    }
    const dateOf = (value) => {
        const date = value === undefined ? new Date() : new Date(Number(value));
        if (Number.isNaN(date.getTime())) throw new RangeError("Invalid time value");
        return date;
    };
    const writeDate = (self, value, marks) => {
        const [options, locales] = of(self);
        return formatDate(dateOf(value), locales, options, marks);
    };
    bound(DateTimeFormat, "format", (self) => (value) => writeDate(self, value));
    publish("DateTimeFormat", DateTimeFormat, {
        formatToParts(value) { return partsOf(writeDate(this, value, mark)); },
        formatRange(from, to) {
            const [first, last] = [writeDate(this, from), writeDate(this, to)];
            const between = japanese(language(of(this)[1])) ? "～" : " – ";
            return first === last ? first : first + between + last;
        },
        resolvedOptions() {
            const [options, locales] = of(this);
            const timeZone = options.timeZone === undefined ? Temporal.Now.timeZoneId() : String(options.timeZone);
            const resolved = {
                locale: tag(locales), calendar: "gregory", numberingSystem: "latn",
                timeZone: /^(etc\/)?(utc|gmt)$/i.test(timeZone) ? "UTC" : timeZone,
            };
            if (options.hour !== undefined || options.timeStyle !== undefined) {
                const twelve = options.hour12 ?? (options.hourCycle ? /^h1[12]$/.test(options.hourCycle) : language(locales) === "en");
                resolved.hourCycle = options.hour12 === undefined && options.hourCycle || (twelve ? "h12" : "h23");
                resolved.hour12 = twelve;
            }
            for (const name of [...DATE, ...TIME, "timeZoneName", "dateStyle", "timeStyle"])
                if (options[name] !== undefined) resolved[name] = options[name];
            return resolved;
        },
    });

    // Words

    const UNIT = /^(second|minute|hour|day|week|month|quarter|year)s?$/;
    function RelativeTimeFormat(locales, input) {
        if (!new.target) throw new TypeError("Constructor Intl.RelativeTimeFormat requires 'new'");
        const options = Object(input ?? {});
        settings.set(this, [{
            locale: tag(locales), style: String(options.style ?? "long"), numeric: String(options.numeric ?? "always"),
            numberingSystem: "latn",
        }, language(locales)]);
    }
    const relative = (self, value, unit) => {
        const [options, to] = of(self);
        const number = Number(value);
        if (!Number.isFinite(number)) throw new RangeError("Invalid number value");
        if (!UNIT.test(String(unit))) throw new RangeError(`Invalid unit argument for format() '${unit}'`);
        return native.relative(number, String(unit), options.style, options.numeric === "auto", japanese(to));
    };
    publish("RelativeTimeFormat", RelativeTimeFormat, {
        format(value, unit) { return relative(this, value, unit); },
        formatToParts(value, unit) {
            const text = relative(this, value, unit);
            const digits = Number(value) !== 0 || of(this)[0].numeric !== "auto"
                ? native.decimal(Math.abs(Number(value)), 0, 3) : "";
            const at = digits ? text.indexOf(digits) : -1;
            if (at < 0) return [{ type: "literal", value: text }];
            const name = String(unit).replace(/s$/, "");
            const parts = partsOf(digitParts(digits, { minimumIntegerDigits: 1, useGrouping: "auto" }));
            return [
                { type: "literal", value: text.slice(0, at) },
                ...parts.map((part) => ({ ...part, unit: name })),
                { type: "literal", value: text.slice(at + digits.length) },
            ].filter((part) => part.value !== "");
        },
        resolvedOptions() { return { ...of(this)[0] }; },
    });

    function ListFormat(locales, input) {
        if (!new.target) throw new TypeError("Constructor Intl.ListFormat requires 'new'");
        const options = Object(input ?? {});
        settings.set(this, [{
            locale: tag(locales), type: String(options.type ?? "conjunction"), style: String(options.style ?? "long"),
        }, language(locales)]);
    }
    const list = (self, items) => {
        const [{ type, style }, to] = of(self);
        const texts = Array.from(items ?? [], (item) => {
            if (typeof item !== "string") throw new TypeError("Iterable yielded a non-String value");
            return mark("element", item) || "\u0001element\u0002\u0003";
        });
        return native.list(texts, type, style, japanese(to));
    };
    publish("ListFormat", ListFormat, {
        format(items) { return plain(list(this, items)); },
        formatToParts(items) { return partsOf(list(this, items)); },
        resolvedOptions() { return { ...of(this)[0] }; },
    });

    function PluralRules(locales, input) {
        if (!new.target) throw new TypeError("Constructor Intl.PluralRules requires 'new'");
        const [number, to] = resolveNumber(locales, { ...input, style: undefined });
        settings.set(this, [{ ...number, type: String(input?.type ?? "cardinal") }, to]);
    }
    publish("PluralRules", PluralRules, {
        select(value) {
            const [options, to] = of(this);
            const number = Math.abs(Number(value));
            if (japanese(to) || !Number.isFinite(number)) return "other";
            const text = decimal(number, options);
            if (options.type !== "ordinal") return text === "1" ? "one" : "other";
            const [ten, hundred] = [number % 10, number % 100];
            const form = { 1: "one", 2: "two", 3: "few" }[ten];
            return form && hundred - ten !== 10 ? form : "other";
        },
        resolvedOptions() {
            const [{ locale, type, ...options }, to] = of(this);
            const pluralCategories = japanese(to) ? ["other"]
                : type === "ordinal" ? ["few", "one", "two", "other"] : ["one", "other"];
            const digits = {};
            for (const name in options) if (/Digits$/.test(name)) digits[name] = options[name];
            return { locale, type, ...digits, pluralCategories };
        },
    });

    function Collator(locales, input) {
        const self = new.target ? this : Object.create(Collator.prototype);
        const options = Object(input ?? {});
        const pick = (name, values) => {
            const value = String(options[name] ?? values[0]);
            if (!values.includes(value))
                throw new RangeError(`Value ${value} out of range for Intl.Collator options property ${name}`);
            return value;
        };
        const resolved = {
            // Every locale has its order here, unlike its words.
            locale: canonical(locales)[0] ?? tag(), usage: pick("usage", ["sort", "search"]),
            sensitivity: pick("sensitivity", ["variant", "base", "accent", "case"]),
            ignorePunctuation: Boolean(options.ignorePunctuation), collation: "default",
            numeric: Boolean(options.numeric), caseFirst: pick("caseFirst", ["false", "upper", "lower"]),
        };
        const { locale, sensitivity, caseFirst, numeric, ignorePunctuation } = resolved;
        const how = [locale, sensitivity, caseFirst, numeric && "numeric", ignorePunctuation && "punctuation"];
        settings.set(self, [resolved, how.filter(Boolean).join(" ")]);
        return self;
    }
    bound(Collator, "compare", (self) => {
        const how = of(self)[1];
        return (left, right) => native.compare(how, String(left), String(right));
    });
    publish("Collator", Collator, { resolvedOptions() { return { ...of(this)[0] }; } });

    function Locale(name, options) {
        if (!new.target) throw new TypeError("Constructor Intl.Locale requires 'new'");
        const [locale] = canonical(String(name));
        const [subtag, ...rest] = locale.split("-");
        const script = options?.script ?? rest.find((part) => /^[A-Z][a-z]{3}$/.test(part));
        const region = options?.region ?? rest.find((part) => /^([A-Z]{2}|\d{3})$/.test(part));
        const parts = { language: options?.language ?? subtag, script, region };
        const baseName = [parts.language, script, region].filter(Boolean).join("-");
        for (const [key, value] of Object.entries({ ...parts, baseName }))
            Object.defineProperty(this, key, { value, enumerable: false });
    }
    Object.defineProperty(Locale.prototype, "toString", {
        value() { return this.baseName; }, writable: true, configurable: true,
    });
    Object.defineProperty(intl, "Locale", { value: Locale, writable: true, configurable: true });

    Object.defineProperty(globalThis, "Intl", { value: intl, writable: true, configurable: true });
    const method = (prototype, name, value) =>
        Object.defineProperty(prototype, name, { value, writable: true, configurable: true });
    method(Number.prototype, "toLocaleString", function toLocaleString(locales, options) {
        return new NumberFormat(locales, options).format(Number.prototype.valueOf.call(this));
    });
    method(BigInt.prototype, "toLocaleString", function toLocaleString(locales, options) {
        return new NumberFormat(locales, options).format(BigInt.prototype.valueOf.call(this));
    });
    method(String.prototype, "localeCompare", function localeCompare(that, locales, options) {
        return new Collator(locales, options).compare(String(this), String(that));
    });
}
