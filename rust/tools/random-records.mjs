// Makes random documents that fit the exported record codecs, so the original
// and the port can be asked the same questions about shapes nobody wrote down.

/** The same numbers for the same seed, on every machine. */
export function makeRandom(seed) {
  let state = seed >>> 0;
  const next = () => {
    state = (state + 0x6d2b79f5) >>> 0;
    let mixed = Math.imul(state ^ (state >>> 15), 1 | state);
    mixed = (mixed + Math.imul(mixed ^ (mixed >>> 7), 61 | mixed)) ^ mixed;
    return ((mixed ^ (mixed >>> 14)) >>> 0) / 4_294_967_296;
  };
  const whole = (from, to) => from + Math.floor(next() * (to - from + 1));
  return {
    chance: (odds) => next() < odds,
    whole,
    pick: (list) => list[whole(0, list.length - 1)],
  };
}

const WORDS = [
  "a",
  "abc",
  "Read the file",
  "café 😀 done",
  "# Heading\n\n- one\n- two",
  "line one\nline two",
  "  spaced  ",
  "image/png",
  "https://example.com/a?b=1",
  "2020-01-02",
  "x/y.ts",
  "a".repeat(64),
  "0123456789abcdef0123456789abcdef01234567",
  "\u00a0\t ",
  "",
  "**Bold** [link](https://example.com)",
  "owner/repo",
  "ui://widget/a",
  "-1",
  "é".repeat(300),
  "Error: exit code 2\nfailed",
  "example.com",
];

/** `make(root)` answers a stored document; `make.variant(root, type)` one kind of turn item. */
export function recordMaker({ roots, nodes }, random) {
  const { chance, pick, whole } = random;
  const string = ({ not, patterns = [], minLength = 0, maxLength = Infinity, nonBlank }) => {
    const fits = WORDS.filter(
      (word) =>
        word.length >= minLength &&
        word.length <= maxLength &&
        (nonBlank !== true || word.trim() !== "") &&
        !(not ?? []).includes(word) &&
        patterns.every(([source, flags]) => new RegExp(source, flags).test(word)),
    );
    return fits.length === 0 ? "abc" : pick(fits);
  };
  const json = (depth) => {
    const kind = whole(0, depth > 2 ? 4 : 6);
    if (kind === 5) return Array.from({ length: whole(0, 3) }, () => json(depth + 1));
    if (kind === 6) {
      return Object.fromEntries(
        Array.from({ length: whole(0, 3) }, () => [
          pick(["text", "content", "type", "isError", "status", "error", "output"]),
          json(depth + 1),
        ]),
      );
    }
    return [null, chance(0.5), whole(-5, 5000), pick(WORDS), "z".repeat(whole(0, 3000))][kind];
  };
  const date = () => new Date(1_770_000_000_000 + whole(0, 9_000_000) * 1000 + whole(0, 999));
  const leaf = (node) => {
    switch (node.t) {
      case "date":
        return date().toISOString();
      case "boolean":
        return chance(0.5);
      case "number": {
        const from = Math.max(node.min ?? -3, -1_000_000);
        const count = whole(from, Math.min(node.max ?? from + 5000, from + 5000));
        return node.int === true || chance(0.7) ? count : count + 0.25;
      }
      case "string":
        return string(node);
      default:
        return json(0);
    }
  };
  const make = (at, depth) => {
    const node = nodes[at];
    if (node.pick !== undefined) return make(node.pick, depth);
    if (node.orElse !== undefined) return make(node.orElse, depth);
    if (node.file !== undefined) return make(node.file, depth);
    if (node.records !== undefined) return [];
    if (node.model !== undefined) return { instanceId: "devReplay", model: "multi-turn" };
    if (node.any !== undefined) {
      const usable = node.any.filter((member) => nodes[member].t !== "never");
      return make(pick(usable), depth + 1);
    }
    if ("is" in node) return node.is;
    if (node.items !== undefined) {
      const count = Math.max(node.minLength ?? 0, depth > 4 ? 0 : whole(0, 2));
      return Array.from({ length: count }, () => make(node.items, depth + 1));
    }
    if (node.fields !== undefined) return fields(node, depth);
    return leaf(node);
  };
  const fields = (node, depth) =>
    Object.fromEntries(
      node.fields
        .filter(([, , optional]) => optional === 0 || chance(depth > 4 ? 0.1 : 0.4))
        .map(([name, at]) => [name, make(at, depth + 1)]),
    );
  const maker = (root) => make(roots[root], 0);
  const typeOf = (at) => {
    const field = nodes[at].fields?.find(([name]) => name === "type");
    return field === undefined ? undefined : nodes[field[1]].is;
  };
  maker.types = nodes[roots.turnItems].any.map(typeOf);
  maker.variant = (root, type) =>
    make(
      nodes[roots[root]].any.find((at) => typeOf(at) === type),
      1,
    );
  return maker;
}
