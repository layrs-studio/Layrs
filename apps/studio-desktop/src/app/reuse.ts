type Value = Record<string, unknown>;

const isObject = (value: unknown): value is Value => typeof value === "object" && value !== null;

/**
 * Returns `previous` when a new JSON answer says the same thing, else `next`
 * holding every part of `previous` that did not change. Views compare by
 * identity, so a poll that brings nothing new renders nothing.
 */
export function reuse<T>(previous: unknown, next: T): T {
  if (previous === next || !isObject(previous) || !isObject(next) || Array.isArray(previous) !== Array.isArray(next)) return next;
  const parts: Value = next;
  const keys = Object.keys(parts);
  let same = keys.length === Object.keys(previous).length;
  for (const key of keys) {
    parts[key] = reuse(previous[key], parts[key]);
    if (parts[key] !== previous[key] || !(key in previous)) same = false;
  }
  return same ? (previous as T) : next;
}
