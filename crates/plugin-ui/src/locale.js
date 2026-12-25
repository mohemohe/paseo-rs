// Boa has no Intl data, so its Date.prototype.toLocale*String ignore both arguments. These
// write what a browser writes in English and Japanese. `appLocale` is what a plugin gets
// without naming a locale. Returns what intl.js makes `Intl` of.
(appLocale) => {
    const LONG = {
        en: {
            months: ["January", "February", "March", "April", "May", "June", "July", "August",
                "September", "October", "November", "December"],
            days: ["Sunday", "Monday", "Tuesday", "Wednesday", "Thursday", "Friday", "Saturday"],
        },
        ja: { days: ["日曜日", "月曜日", "火曜日", "水曜日", "木曜日", "金曜日", "土曜日"] },
    };
    LONG.gb = LONG.en;
    const DATE = ["weekday", "year", "month", "day"];
    const TIME = ["hour", "minute", "second", "fractionalSecondDigits"];
    const DATE_STYLES = {
        full: { weekday: "long", year: "numeric", month: "long", day: "numeric" },
        long: { year: "numeric", month: "long", day: "numeric" },
        medium: { year: "numeric", month: "short", day: "numeric" },
        short: { year: "2-digit", month: "numeric", day: "numeric" },
    };
    const UTC = /^(etc\/)?(utc|gmt)$/i;
    const { ZonedDateTime } = globalThis.Temporal;
    // The zones English names by abbreviation, by their standard offset in hours.
    const AMERICAN = {
        "America/New_York": ["E", -5], "America/Detroit": ["E", -5], "America/Toronto": ["E", -5],
        "America/Chicago": ["C", -6], "America/Denver": ["M", -7], "America/Phoenix": ["M", -7],
        "America/Los_Angeles": ["P", -8], "America/Anchorage": ["AK", -9],
    };
    const AMERICAN_LONG = {
        E: ["Eastern", "米国東部"], C: ["Central", "米国中部"], M: ["Mountain", "米国山岳"],
        P: ["Pacific", "米国太平洋"], AK: ["Alaska", "アラスカ"],
    };
    // A browser rejects a zone it does not know, and so does this.
    const zoned = (date, timeZone) =>
        new ZonedDateTime(BigInt(date.getTime()) * 1000000n, String(timeZone));
    // Tells apart the parts of a date while `Intl.DateTimeFormat.formatToParts` asks for them.
    const plain = (type, text) => String(text);
    let mark = plain;
    const pad = (value, width = 2) => String(value).padStart(width, "0");

    const language = (locales) => {
        for (const locale of [locales ?? [], appLocale].flat()) {
            const [name, region] = String(locale).toLowerCase().split("-");
            if (name === "en" && region === "gb") return "gb";
            if (name === "ja" || name === "en") return name;
        }
        return "en";
    };
    // The locale that `language` settled on.
    const tag = (locales) =>
        [locales ?? [], appLocale].flat().map(String).find((name) => /^(en|ja)(-|$)/i.test(name)) ?? "en";

    const fields = (date, timeZone) => {
        if (timeZone !== undefined && !UTC.test(timeZone)) {
            const at = zoned(date, timeZone);
            return {
                year: at.year, month: at.month - 1, day: at.day, weekday: at.dayOfWeek % 7,
                hour: at.hour, minute: at.minute, second: at.second, millisecond: at.millisecond,
            };
        }
        const get = UTC.test(timeZone ?? "")
            ? (name) => date[`getUTC${name}`]()
            : (name) => date[`get${name}`]();
        return {
            year: get("FullYear"), month: get("Month"), day: get("Date"), weekday: get("Day"),
            hour: get("Hours"), minute: get("Minutes"), second: get("Seconds"),
            millisecond: get("Milliseconds"),
        };
    };

    const zoneText = (date, timeZone, language, style) => {
        const named = style !== "shortOffset" && style !== "longOffset";
        const utc = UTC.test(timeZone ?? "");
        const long = style === "long";
        const japanese = language === "ja";
        if (utc && named) return !long ? "UTC" : japanese ? "協定世界時" : "Coordinated Universal Time";
        const offset = utc ? 0 : timeZone === undefined
            ? -date.getTimezoneOffset()
            : zoned(date, timeZone).offsetNanoseconds / 60e9;
        const american = named && (long || language === "en") && AMERICAN[timeZone];
        if (american) {
            const standard = offset === american[1] * 60;
            if (!long) return american[0] + (standard ? "ST" : "DT");
            const [english, translated] = AMERICAN_LONG[american[0]];
            return japanese
                ? translated + (standard ? "標準時" : "夏時間")
                : `${english} ${standard ? "Standard" : "Daylight"} Time`;
        }
        if (named && (long || japanese) && offset === 540 && /^(asia\/tokyo|japan)$/i.test(timeZone ?? "Japan"))
            return !long ? "JST" : japanese ? "日本標準時" : "Japan Standard Time";
        const minutes = Math.abs(offset) % 60;
        const hours = Math.floor(Math.abs(offset) / 60);
        if (!offset) return "GMT";
        const sign = offset < 0 ? "-" : "+";
        if (style === "longOffset") return `GMT${sign}${pad(hours)}:${pad(minutes)}`;
        return `GMT${sign}${hours}${minutes ? `:${pad(minutes)}` : ""}`;
    };

    const styled = (options, language) => {
        const { dateStyle, timeStyle } = options;
        if (dateStyle === undefined && timeStyle === undefined) return options;
        let date = DATE_STYLES[dateStyle] ?? {};
        // Japanese writes the shorter styles in digits.
        if (language === "ja" && (dateStyle === "medium" || dateStyle === "short"))
            date = { year: "numeric", month: "2-digit", day: "2-digit" };
        if (language === "gb" && dateStyle === "short")
            date = { year: "numeric", month: "2-digit", day: "2-digit" };
        const time = timeStyle === undefined ? {} : {
            hour: "numeric", minute: "2-digit",
            ...(timeStyle === "short" ? {} : { second: "2-digit" }),
            ...(timeStyle === "long" ? { timeZoneName: "short" } : {}),
            ...(timeStyle === "full" ? { timeZoneName: "long", spelled: true } : {}),
        };
        return {
            ...date, ...time, hour12: options.hour12, hourCycle: options.hourCycle,
            timeZone: options.timeZone,
        };
    };

    const dateText = (at, options, language) => {
        const { weekday, year, month, day } = options;
        const number = (value, style) => (style === "2-digit" ? pad(value % 100) : String(value));
        const y = year && number(at.year, year);
        const d = day && number(at.day, day);
        const digits = !month || month === "numeric" || month === "2-digit";
        const m = month && digits && number(at.month + 1, month);
        const [Y, M, D] = [y && mark("year", y), m && mark("month", m), d && mark("day", d)];
        const dayName = LONG[language].days[at.weekday];
        if (language === "ja") {
            const name = weekday && mark("weekday", weekday === "long" ? dayName : dayName[0]);
            const units = !digits || [y, m, d].filter(Boolean).length === 1;
            const text = units
                ? [y && `${Y}年`, month && `${M || mark("month", at.month + 1)}月`, d && `${D}日`]
                    .filter(Boolean).join("")
                : [Y, M, D].filter(Boolean).join("/");
            if (!name || !text) return name || text;
            return weekday === "long" ? text + name : `${text}(${name})`;
        }
        const name = weekday
            && mark("weekday", weekday === "long" ? dayName : dayName.slice(0, weekday === "narrow" ? 1 : 3));
        let text;
        if (language === "gb") {
            const named = digits ? m && d ? pad(m) : m : LONG.en.months[at.month];
            const middle = digits || month === "long" ? named
                : month === "narrow" ? named[0] : named.slice(0, at.month === 8 ? 4 : 3);
            text = [d && mark("day", digits && m ? pad(d) : d), middle && mark("month", middle), Y].filter(Boolean)
                .join(digits ? "/" : " ");
            if (!name || !text) return name || text;
            return name + (y && month && !digits ? ", " : " ") + text;
        }
        if (digits) {
            text = [M, D, Y].filter(Boolean).join("/");
        } else {
            const full = LONG.en.months[at.month];
            const monthName = month === "long" ? full : full.slice(0, month === "narrow" ? 1 : 3);
            text = [mark("month", monthName), D].filter(Boolean).join(" ");
            if (y) text += (d ? ", " : " ") + Y;
        }
        if (!name || !text) return name || text;
        // A weekday with only the day of the month reads "25 Friday".
        return d && !month && !y ? `${D} ${name}` : `${name}, ${text}`;
    };

    const timeText = (at, options, language) => {
        const { hour, minute, second, fractionalSecondDigits, hour12, hourCycle } = options;
        const twelve = hour12 ?? (hourCycle ? /^h1[12]$/.test(hourCycle) : language === "en");
        const parts = [];
        if (hour) {
            const cycle = hour12 === undefined ? hourCycle : undefined;
            const midnight = cycle === "h11" ? 0 : twelve ? 12 : cycle === "h24" ? 24 : 0;
            const value = (twelve ? at.hour % 12 : at.hour) || midnight;
            const wide = hour === "2-digit" || (!twelve && language !== "ja");
            parts.push(mark("hour", wide ? pad(value) : value));
        }
        if (minute) parts.push(mark("minute", hour || second ? pad(at.minute) : at.minute));
        if (second) parts.push(mark("second", minute ? pad(at.second) : at.second));
        // Only the full style of Japanese in 24 hours has units on its time.
        let text = options.spelled && language === "ja" && !twelve
            ? parts.map((part, index) => part + "時分秒"[index]).join("")
            : parts.join(":");
        if (fractionalSecondDigits) {
            const fraction = pad(at.millisecond, 3).slice(0, fractionalSecondDigits);
            text += (text && ".") + mark("fractionalSecond", fraction);
        }
        if (language === "ja") {
            if (hour && !minute) text += "時";
            return hour && twelve ? mark("dayPeriod", at.hour < 12 ? "午前" : "午後") + text : text;
        }
        const [am, pm] = language === "gb" ? ["am", "pm"] : ["AM", "PM"];
        return hour && twelve ? `${text} ${mark("dayPeriod", at.hour < 12 ? am : pm)}` : text;
    };

    const formatDate = (date, locales, input, marks = plain) => {
        const to = language(locales);
        const options = styled(input ?? {}, to);
        const at = fields(date, options.timeZone);
        mark = marks;
        try {
            const day = dateText(at, options, to);
            let clock = timeText(at, options, to);
            if (options.timeZoneName) {
                const zone = zoneText(date, options.timeZone, to, options.timeZoneName);
                clock += (clock && " ") + mark("timeZoneName", zone);
            }
            if (!day || !clock) return day || clock;
            // Only a weekday stands right before its time.
            const alone = options.weekday && !options.year && !options.month && !options.day;
            if (to === "ja") return alone ? `${clock} (${day})` : `${day} ${clock}`;
            return day + (alone ? " " : options.month === "long" ? " at " : ", ") + clock;
        } finally {
            mark = plain;
        }
    };

    // `required` components decide whether the defaults apply, as in ToDateTimeOptions.
    const define = (name, required, defaults) => {
        const format = function (locales, input) {
            const time = Date.prototype.getTime.call(this);
            if (Number.isNaN(time)) return "Invalid Date";
            let options = styled(input ?? {}, language(locales));
            if (!required.some((key) => options[key] !== undefined))
                options = { ...options, ...defaults };
            return formatDate(this, locales, options);
        };
        Object.defineProperty(format, "name", { value: name });
        Object.defineProperty(Date.prototype, name, {
            value: format, writable: true, configurable: true, enumerable: false,
        });
    };
    const date = { year: "numeric", month: "numeric", day: "numeric" };
    const time = { hour: "numeric", minute: "2-digit", second: "2-digit" };
    define("toLocaleString", [...DATE, ...TIME], { ...date, ...time });
    define("toLocaleDateString", DATE, date);
    define("toLocaleTimeString", TIME, time);
    return { language, formatDate, tag };
}
