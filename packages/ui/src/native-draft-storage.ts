/** Bounded local data only. Each schema supplies closed scope/input adapters. */
type DraftStorage = Pick<Storage, "getItem" | "setItem" | "removeItem" | "key" | "length">;
export type LocalDraft<Scope, Input> = {
  id: string;
  /** Names the words, whichever window goes on with them, until they are sent or deleted. */
  key: string;
  updatedAt: number;
  scope: Scope;
  input: Input;
};
export const DRAFT_MAX_BYTES = 64 * 1024;
export const DRAFT_TOTAL_BYTES = 256 * 1024;
/** A draft as it is stored, under its id. */
const stored = ({ id, ...draft }: LocalDraft<unknown, unknown>) => JSON.stringify(draft);
const bytes = (drafts: LocalDraft<unknown, unknown>[]) => drafts.reduce((total, draft) => total + new TextEncoder().encode(stored(draft)).byteLength, 0);
/** These drafts without those. */
export const without = <Draft extends { id: string }>(drafts: Draft[], those: Draft[]) => drafts.filter(({ id }) => !those.some((draft) => draft.id === id));
const valid = (id: unknown) => typeof id === "string" && /^[A-Za-z0-9_.:-]{16,128}$/.test(id);

/**
 * Every draft is an item of its own that never changes: other words are another
 * item. An item only goes in two ways: `forget`, once the person deleted or sent
 * it, and `save`, once what takes its place is stored, and read again. So no
 * window loses words that another one never saw, and nothing goes with time,
 * whatever the clock says. `version` is the field of a scope that tells the
 * versions of one target apart.
 */
export function createDraftStore<Scope extends object, Input extends object>(
  schema: string,
  version: keyof Scope,
  empty: Input,
  cleanScope: (value: Scope) => Scope,
  cleanInput: (value: Input) => Input,
) {
  type Entry = LocalDraft<Scope, Input>;
  /** What tells drafts apart. */
  type Words = Pick<Entry, "scope" | "input" | "key">;
  const prefix = `${schema}:`;
  /** What a draft is written for, whichever version of it. */
  const target = (scope: Scope) => prefix + JSON.stringify({ ...scope, [version]: null });

  /** Throws when it is not a draft. */
  function entry({ id, key, updatedAt, scope, input }: Entry): Entry {
    if (!valid(id) || !valid(key) || typeof updatedAt !== "number" || Number.isNaN(new Date(updatedAt).getTime())) throw new Error("Brouillon invalide.");
    return { id, key, updatedAt, scope: cleanScope(scope), input: cleanInput(input) };
  }
  /** An item that is no draft is left as it is, and hides no other. Throws when the storage does. */
  function find(storage: DraftStorage, id: string) {
    const text = storage.getItem(prefix + id)!;
    try {
      return [entry({ ...JSON.parse(text), id })];
    } catch {
      return [];
    }
  }
  function load(storage: DraftStorage) {
    const items = Array.from({ length: storage.length }, (_, index) => storage.key(index)!).filter((item) => item.startsWith(prefix));
    return items.flatMap((item) => find(storage, item.slice(prefix.length)));
  }
  const holds = (storage: DraftStorage, { id }: Entry) => find(storage, id).length > 0;
  /** Words that cannot be stored are like no others. */
  function words({ key, scope, input }: Words) {
    try {
      return JSON.stringify([key, cleanScope(scope), cleanInput(input)]);
    } catch {
      return Symbol();
    }
  }
  const same = (left: Words, right: Words) => words(left) === words(right);
  /** Every item that holds these words. */
  const copies = (storage: DraftStorage, draft: Words) => load(storage).filter((item) => same(item, draft));
  /** Only for `save` and `forget`. */
  function remove(storage: DraftStorage, drafts: Entry[]) {
    for (const { id } of drafts) storage.removeItem(prefix + id);
  }

  return {
    empty,
    target,
    clean: cleanInput,
    holds,
    same,
    copies,
    isBlank(input: Input) {
      try {
        return JSON.stringify(cleanInput(input)) === JSON.stringify(empty);
      } catch {
        return false;
      }
    },
    /** The drafts of this target, for every version, the last written first. The same words are there once. */
    read(storage: DraftStorage, scope: Scope) {
      const wanted = target(cleanScope(scope));
      const drafts = load(storage).filter((draft) => target(draft.scope) === wanted).sort((a, b) => b.updatedAt - a.updatedAt);
      const all = drafts.map(words);
      return drafts.filter((_, index) => all.indexOf(all[index]) === index);
    },
    /** Stores these words in the new item `id`, in the place of `own`: what this window wrote before, or the same words, left by a closed window. */
    save(storage: DraftStorage, fresh: Omit<Entry, "updatedAt">, own: Entry[], updatedAt = Date.now()) {
      const draft = entry({ ...fresh, updatedAt });
      const all = load(storage);
      const size = bytes([draft]);
      // There is always room for what is no longer than the items that it takes the place of.
      if (size > DRAFT_MAX_BYTES || bytes(without(all, own)) + size > Math.max(DRAFT_TOTAL_BYTES, bytes(all)))
        throw new Error("Brouillon trop long, ou trop de brouillons sur cet appareil.");
      storage.setItem(prefix + draft.id, stored(draft));
      if (!holds(storage, draft)) throw new Error("Brouillon non enregistré.");
      try {
        remove(storage, own);
      } catch {
        // These words are stored. The former ones stay among the drafts.
      }
      return draft;
    },
    /** Removes every copy of `draft`, then `own`: as long as another one stays, this window can try again. */
    forget(storage: DraftStorage, own: Entry[], draft?: Words) {
      remove(storage, [...without(draft ? copies(storage, draft) : [], own), ...own]);
    },
  };
}
export type DraftStore<Scope extends object, Input extends object> = ReturnType<typeof createDraftStore<Scope, Input>>;
