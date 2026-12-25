// Built-in functions that call back into scripts or loop over their iterators.
//
// The engine's own versions loop in native code, where nothing is counted. These are written in
// JavaScript and rewritten like any script, so each turn costs a step. `N` holds natives from
// `builtins.rs`. The result maps the objects to extend to their new methods.
(function (N) {
  "use strict";

  const GLOBAL = 1, STICKY = 2, WIDE = 4;

  function callable(f) {
    if (typeof f !== "function") N.fail("a function is needed");
    return f;
  }

  // Calls `f` as the array methods do: with an item, its index, and the array.
  function visit(f, self, item, index, list) {
    return self === undefined ? f(item, index, list) : N.call(f, self, item, index, list);
  }

  function drain(items) {
    const out = [];
    for (const item of items) out[out.length] = item;
    return out;
  }

  function find(list, f, self, from, step) {
    callable(f);
    const n = N.length(list);
    for (let i = from < 0 ? n - 1 : 0; i >= 0 && i < n; i += step) {
      const item = list[i];
      if (visit(f, self, item, i, list)) return [i, item];
    }
    return [-1, undefined];
  }

  function reduce(list, f, given, start, first, step) {
    callable(f);
    const n = N.length(list);
    let i = first < 0 ? n - 1 : 0;
    let result = start;
    let has = given;
    for (; i >= 0 && i < n; i += step) {
      if (!(i in list)) continue;
      if (has) result = f(result, list[i], i, list);
      else { result = list[i]; has = true; }
    }
    if (!has) N.fail("reduce of an empty array needs a first value");
    return result;
  }

  function byText(a, b) {
    return a[0] < b[0] ? -1 : a[0] > b[0] ? 1 : 0;
  }

  // Merge sort: stable, and safe with a comparison that contradicts itself.
  function sorted(items, compare) {
    let from = items, to = [];
    const n = items.length;
    for (let width = 1; width < n; width *= 2) {
      for (let low = 0; low < n; low += 2 * width) {
        const middle = N.min(low + width, n), high = N.min(low + 2 * width, n);
        let a = low, b = middle;
        for (let k = low; k < high; k++) {
          if (a < middle && (b >= high || !(compare(from[a], from[b]) > 0))) to[k] = from[a++];
          else to[k] = from[b++];
        }
      }
      const other = from;
      from = to;
      to = other;
    }
    return from;
  }

  function sort(list, compare) {
    if (compare !== undefined) callable(compare);
    const n = N.length(list), items = [];
    let empty = 0;
    for (let i = 0; i < n; i++) {
      if (!(i in list)) continue;
      const item = list[i];
      if (item === undefined) empty++;
      else items[items.length] = compare === undefined ? [N.text(item), item] : item;
    }
    const result = sorted(items, compare === undefined ? byText : compare);
    const m = result.length;
    for (let i = 0; i < m; i++) list[i] = compare === undefined ? result[i][1] : result[i];
    for (let i = m; i < m + empty; i++) list[i] = undefined;
    for (let i = m + empty; i < n; i++) delete list[i];
    return list;
  }

  function flatten(out, list, depth) {
    const n = N.length(list);
    for (let i = 0; i < n; i++) {
      if (!(i in list)) continue;
      const item = list[i];
      if (depth > 0 && N.isArray(item)) flatten(out, item, depth - 1);
      else out[out.length] = item;
    }
    return out;
  }

  // ----- Regular expressions and text -----

  // Finds a match as `exec` does, with `lastIndex`.
  function exec(re, s) {
    const moves = N.flags(re) & (GLOBAL | STICKY);
    let at = 0;
    if (moves) {
      at = N.toLength(re.lastIndex);
      if (at > s.length) {
        re.lastIndex = 0;
        return null;
      }
    }
    const m = N.exec(re, s, at);
    if (moves) re.lastIndex = m === null ? 0 : m.index + m[0].length;
    return m;
  }

  function all(re, s) {
    const out = [];
    const wide = N.flags(re) & WIDE;
    let at = 0;
    re.lastIndex = 0;
    while (at <= s.length) {
      const m = N.exec(re, s, at);
      if (m === null) break;
      out[out.length] = m;
      at = m.index + m[0].length;
      if (m[0] === "") at += wide ? N.charLength(s, at) : 1;
    }
    return out;
  }

  function allText(s, wanted) {
    const out = [];
    let at = N.find(s, wanted, 0);
    while (at >= 0) {
      const m = [wanted];
      m.index = at;
      out[out.length] = m;
      at = N.find(s, wanted, at + (wanted.length || 1));
    }
    return out;
  }

  function replace(self, wanted, replacement, every) {
    const s = N.self(self);
    let found;
    if (N.isRegExp(wanted)) {
      if (N.flags(wanted) & GLOBAL) found = all(wanted, s);
      else if (every) N.fail("replaceAll needs a pattern with the g flag");
      else {
        const m = exec(wanted, s);
        found = m === null ? [] : [m];
      }
    } else {
      found = allText(s, N.text(wanted));
      if (!every && found.length > 1) found.length = 1;
    }
    const f = typeof replacement === "function" ? replacement : null;
    const template = f === null ? N.text(replacement) : "";
    const out = [];
    let from = 0;
    for (let i = 0; i < found.length; i++) {
      const m = found[i];
      out[out.length] = N.cut(s, from, m.index);
      if (f === null) out[out.length] = N.expand(template, s, m);
      else {
        const args = drain(m);
        args[args.length] = m.index;
        args[args.length] = s;
        if (m.groups !== undefined) args[args.length] = m.groups;
        out[out.length] = N.text(N.apply(f, undefined, args));
      }
      from = m.index + m[0].length;
    }
    out[out.length] = N.cut(s, from, s.length);
    return N.join(out, "");
  }

  function pattern(value) {
    if (N.isRegExp(value)) return value;
    return N.regExp(value === undefined ? "" : N.text(value));
  }

  // ----- JSON -----

  function stringify(value, replacer, space) {
    const change = typeof replacer === "function" ? replacer : null;
    let allowed = null;
    if (change === null && N.isArray(replacer)) {
      allowed = new Set();
      for (let i = 0; i < replacer.length; i++) {
        const name = N.unbox(replacer[i]);
        if (typeof name === "string" || typeof name === "number") allowed.add(N.text(name));
      }
      allowed = drain(allowed);
    }
    const width = N.unbox(space);
    const indent = typeof width === "number"
      ? N.cut("          ", 0, N.min(10, N.toLength(width)))
      : typeof width === "string" ? N.cut(width, 0, 10) : "";
    const colon = indent === "" ? ":" : ": ";
    const out = [], path = [];

    // The value to write for a property, or undefined to leave it out.
    function prepare(holder, key) {
      let v = holder[key];
      if (v !== null && typeof v === "object" && typeof v.toJSON === "function") v = v.toJSON(key);
      if (change !== null) v = N.call(change, holder, key, v);
      v = N.unbox(v);
      return typeof v === "function" || typeof v === "symbol" ? undefined : v;
    }

    function write(v, margin) {
      if (v === null || typeof v === "boolean") out[out.length] = v === null ? "null" : v ? "true" : "false";
      else if (typeof v === "string") out[out.length] = N.quote(v);
      else if (typeof v === "number") out[out.length] = v - v === 0 ? N.text(v) : "null";
      else {
        for (let i = 0; i < path.length; i++) {
          if (path[i] === v) N.fail("an object that contains itself has no JSON text");
        }
        path[path.length] = v;
        const list = N.isArray(v);
        const inner = indent === "" ? "" : margin + indent;
        const keys = list ? null : allowed === null ? N.keys(v) : allowed;
        const n = list ? N.length(v) : keys.length;
        let count = 0;
        out[out.length] = list ? "[" : "{";
        for (let i = 0; i < n; i++) {
          const key = list ? N.text(i) : keys[i];
          const item = prepare(v, key);
          if (item === undefined && !list) continue;
          if (count++ > 0) out[out.length] = ",";
          out[out.length] = inner;
          if (!list) {
            out[out.length] = N.quote(key);
            out[out.length] = colon;
          }
          write(item === undefined ? null : item, inner);
        }
        if (count > 0) out[out.length] = margin;
        out[out.length] = list ? "]" : "}";
        path.length -= 1;
      }
    }

    const root = prepare({ "": value }, "");
    if (root === undefined) return undefined;
    write(root, indent === "" ? "" : "\n");
    return N.join(out, "");
  }

  function revive(holder, key, f) {
    const v = holder[key];
    if (v !== null && typeof v === "object") {
      const keys = N.keys(v);
      for (let i = 0; i < keys.length; i++) {
        const item = revive(v, keys[i], f);
        if (item === undefined) delete v[keys[i]];
        else v[keys[i]] = item;
      }
    }
    return N.call(f, holder, key, v);
  }

  return {
    "drain": { drain },
    "Array": {
      from(items, f, self) {
        if (f !== undefined) callable(f);
        const list = N.isIterable(items) ? drain(items) : N.items(items);
        if (f === undefined) return list;
        for (let i = 0; i < list.length; i++) {
          list[i] = self === undefined ? f(list[i], i) : N.call(f, self, list[i], i);
        }
        return list;
      },
      of(...items) { return items; },
    },
    "Array.prototype": {
      concat(...items) {
        const out = flatten([], [N.object(this)], 1);
        return flatten(out, items, 1);
      },
      every(f, self) {
        const list = N.object(this), n = N.length(list);
        callable(f);
        for (let i = 0; i < n; i++) if (i in list && !visit(f, self, list[i], i, list)) return false;
        return true;
      },
      some(f, self) {
        const list = N.object(this), n = N.length(list);
        callable(f);
        for (let i = 0; i < n; i++) if (i in list && visit(f, self, list[i], i, list)) return true;
        return false;
      },
      forEach(f, self) {
        const list = N.object(this), n = N.length(list);
        callable(f);
        for (let i = 0; i < n; i++) if (i in list) visit(f, self, list[i], i, list);
      },
      map(f, self) {
        const list = N.object(this), n = N.length(list), out = [];
        callable(f);
        out.length = n;
        for (let i = 0; i < n; i++) if (i in list) out[i] = visit(f, self, list[i], i, list);
        return out;
      },
      filter(f, self) {
        const list = N.object(this), n = N.length(list), out = [];
        callable(f);
        for (let i = 0; i < n; i++) {
          if (!(i in list)) continue;
          const item = list[i];
          if (visit(f, self, item, i, list)) out[out.length] = item;
        }
        return out;
      },
      find(f, self) { return find(N.object(this), f, self, 0, 1)[1]; },
      findIndex(f, self) { return find(N.object(this), f, self, 0, 1)[0]; },
      findLast(f, self) { return find(N.object(this), f, self, -1, -1)[1]; },
      findLastIndex(f, self) { return find(N.object(this), f, self, -1, -1)[0]; },
      reduce(f, start) { return reduce(N.object(this), f, arguments.length > 1, start, 0, 1); },
      reduceRight(f, start) { return reduce(N.object(this), f, arguments.length > 1, start, -1, -1); },
      sort(compare) { return sort(N.object(this), compare); },
      flat(depth) { return flatten([], N.object(this), depth === undefined ? 1 : +depth || 0); },
      flatMap(f, self) {
        const list = N.object(this), n = N.length(list), out = [];
        callable(f);
        for (let i = 0; i < n; i++) if (i in list) flatten(out, [visit(f, self, list[i], i, list)], 1);
        return out;
      },
      toReversed() {
        const list = N.object(this), out = [];
        for (let i = N.length(list) - 1; i >= 0; i--) out[out.length] = list[i];
        return out;
      },
      toSorted(compare) { return sort(N.items(this), compare); },
      toSpliced(...args) {
        const out = N.items(this);
        out.splice(...args);
        return out;
      },
      with(index, value) {
        const out = N.items(this);
        let at = N.integer(index);
        if (at < 0) at += out.length;
        if (at < 0 || at >= out.length) N.failRange("index is outside the array");
        out[at] = value;
        return out;
      },
      toString() { return typeof this.join === "function" ? this.join() : "[object Object]"; },
      toLocaleString() {
        const list = N.object(this), n = N.length(list), out = [];
        for (let i = 0; i < n; i++) {
          const item = list[i];
          out[i] = item === undefined || item === null ? "" : N.text(item.toLocaleString());
        }
        return N.join(out, ",");
      },
    },
    "Function.prototype": {
      bind(self, ...first) {
        const f = callable(this);
        const bound = function (...rest) {
          return new.target ? new f(...first, ...rest) : N.apply(f, self, [...first, ...rest]);
        };
        bound.prototype = f.prototype;
        return bound;
      },
    },
    "Object": {
      fromEntries(entries) {
        const out = {};
        for (const entry of entries) out[entry[0]] = entry[1];
        return out;
      },
    },
    "Object.prototype": { toLocaleString() { return this.toString(); } },
    "Error.prototype": {
      toString() {
        const name = this.name === undefined ? "Error" : N.text(this.name);
        const message = this.message === undefined ? "" : N.text(this.message);
        return name === "" ? message : message === "" ? name : name + ": " + message;
      },
    },
    "Date.prototype": {
      toJSON() {
        const time = this.valueOf();
        return typeof time === "number" && time - time !== 0 ? null : this.toISOString();
      },
    },
    "RegExp.prototype": {
      exec(text) { return exec(this, N.text(text)); },
      test(text) { return exec(this, N.text(text)) !== null; },
      toString() { return "/" + this.source + "/" + this.flags; },
    },
    "Map.prototype": {
      forEach(f, self) {
        callable(f);
        for (const entry of N.mapEntries(this)) visit(f, self, entry[1], entry[0], this);
      },
    },
    "Set.prototype": {
      forEach(f, self) {
        callable(f);
        for (const item of N.setValues(this)) visit(f, self, item, item, this);
      },
    },
    "fill": {
      map(target, entries) {
        for (const entry of entries) {
          if (entry === null || typeof entry !== "object") N.fail("an entry must be an object");
          target.set(entry[0], entry[1]);
        }
      },
      set(target, items) { for (const item of items) target.add(item); },
    },
    "JSON": {
      stringify,
      parse(text, reviver) {
        const value = N.parse(N.text(text));
        return typeof reviver === "function" ? revive({ "": value }, "", reviver) : value;
      },
    },
    "String": {
      raw(strings, ...values) {
        const texts = strings.raw, n = N.length(texts), out = [];
        for (let i = 0; i < n; i++) {
          out[out.length] = N.text(texts[i]);
          if (i + 1 < n && i < values.length) out[out.length] = N.text(values[i]);
        }
        return N.join(out, "");
      },
    },
    "String.prototype": {
      concat(...texts) {
        const out = [N.self(this)];
        for (let i = 0; i < texts.length; i++) out[out.length] = N.text(texts[i]);
        return N.join(out, "");
      },
      replace(wanted, replacement) { return replace(this, wanted, replacement, false); },
      replaceAll(wanted, replacement) { return replace(this, wanted, replacement, true); },
      search(value) {
        const m = N.exec(pattern(value), N.self(this), 0);
        return m === null ? -1 : m.index;
      },
      match(value) {
        const s = N.self(this), re = pattern(value);
        if (!(N.flags(re) & GLOBAL)) return exec(re, s);
        const found = all(re, s);
        for (let i = 0; i < found.length; i++) found[i] = found[i][0];
        return found.length === 0 ? null : found;
      },
      matchAll(value) {
        const s = N.self(this), re = pattern(value);
        if (N.isRegExp(value) && !(N.flags(re) & GLOBAL)) N.fail("matchAll needs a pattern with the g flag");
        return N.values(all(re, s));
      },
      split(separator, limit) {
        const s = N.self(this), most = limit === undefined ? 4294967295 : limit >>> 0;
        if (!N.isRegExp(separator)) {
          return N.split(s, separator === undefined ? undefined : N.text(separator), most);
        }
        const out = [];
        if (most === 0) return out;
        if (s === "") return N.exec(separator, s, 0) === null ? [s] : out;
        let from = 0, at = 0;
        while (at < s.length) {
          const m = N.exec(separator, s, at);
          if (m === null || m.index >= s.length) break;
          const end = m.index + m[0].length;
          if (end === from) {
            at = m.index + 1;
            continue;
          }
          out[out.length] = N.cut(s, from, m.index);
          for (let i = 1; i < m.length && out.length < most; i++) out[out.length] = m[i];
          if (out.length >= most) return out;
          from = at = end;
        }
        out[out.length] = N.cut(s, from, s.length);
        return out;
      },
    },
  };
})
