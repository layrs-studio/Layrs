import { useLayoutEffect, useSyncExternalStore } from "react";
import { digest } from "./lenses/verify";
import { without, type DraftStore, type LocalDraft } from "./native-draft-storage";

/** A request sent with some words: the last version there was then, its key, and why nothing confirmed it. */
type Attempt<Scope> = { latest: Scope; id?: string; error?: unknown };
type State<Scope, Input> = {
  /** The version these words are written for: the last one, unless they were begun for an earlier one. */
  scope: Scope;
  input: Input;
  /** Names these words, in every window, until they are sent or deleted. */
  key: string;
  /** What these words take the place of, once they are stored: the last ones that this window stored, or the same ones, left by a closed window. */
  own: LocalDraft<Scope, Input>[];
  /** Whether the device holds what is written here, refused it, or lost it: these very words were sent or deleted. */
  device: keyof typeof unsaved;
  /** What the last action did. */
  notice: string;
  /** The last request sent with these words. */
  attempt: Attempt<Scope> | null;
  /** The other drafts of this target, for every version. */
  others: LocalDraft<Scope, Input>[];
};
/** Said for as long as it is true, whatever else is. */
const unsaved = {
  holds: "",
  refused: "Brouillon non enregistré : texte trop long, ou stockage indisponible ou plein (supprimez alors un ancien brouillon dans sa revue). Votre saisie reste dans cette fenêtre.",
  lost: "Votre saisie n’est plus enregistrée : son brouillon a été envoyé ou supprimé. Elle reste dans cette fenêtre.",
};
const gone = "Les brouillons ont changé entre-temps : voici la liste à jour.";
const failed = "Le stockage de cet appareil ne répond pas : le brouillon peut y être encore.";
type Form<Scope extends object, Input extends object> = ReturnType<typeof createForm<Scope, Input>>;

/** By target. A form outlives its page: what was being written is there when the page opens again, and an answer still reaches it. */
const forms = new Map<string, Form<any, any>>();
/** This window, or another one, stored or removed something. Words that are stored at last may leave room for the ones that wait before them. */
function wake() {
  for (const form of forms.values()) if (form.hear()) return wake();
}
// The last two serve a window that did not hear of it: used again, or closed while words are waiting for room.
for (const event of ["storage", "focus", "pagehide"]) window.addEventListener(event, wake);

/**
 * What is written in one form of this window. Its words only go away when the
 * person deletes them, or once the server accepted them from this window.
 */
function createForm<Scope extends object, Input extends object>(store: DraftStore<Scope, Input>, latest: Scope) {
  type Draft = LocalDraft<Scope, Input>;
  const name = crypto.randomUUID();
  /** Begins the id of every draft that this form stores. The lock of this name tells the other windows that this one is open; with a dot, it is not granted. */
  let here = `.${name}`;
  navigator.locks
    ?.request(name, () => {
      here = name;
      reread();
      return new Promise(() => {});
    })
    .catch(() => {});
  const start = (notice = "") => ({ scope: latest, input: store.empty, key: crypto.randomUUID(), own: [], device: "holds" as const, notice, attempt: null });
  let state: State<Scope, Input> = { ...start(), others: [] };
  const views = new Set<() => void>();
  const mine = ({ id }: Draft) => id.includes(name); // Stored by this window, whether it had its lock or not.
  const borrowed = () => !state.own.every(({ id }) => id.startsWith(`${here}.`)); // These words are to be stored in the place of those, under the name of the lock.
  const waits = () => state.device === "refused" || borrowed();

  function update(patch: Partial<State<Scope, Input>>) {
    state = { ...state, ...patch };
    for (const view of views) view();
  }
  /** Shows the drafts that are stored by now, but for the words that are here. */
  const list = () => update({ others: without(store.read(localStorage, latest), state.own).filter((draft) => !store.same(draft, state)) });
  /** Shows what is stored by now, and returns whether words that waited are. Throws when the storage does not answer. */
  function refresh() {
    if (state.device === "holds" && state.own.length && !store.copies(localStorage, state).length) update({ own: [], device: "lost", notice: "" });
    const waited = waits();
    if (waited) keep(borrowed() ? state.notice : ""); // There may be room by now.
    list();
    return waited && !waits();
  }
  /** Something was stored or removed. */
  function reread() {
    try {
      return refresh();
    } catch {
      return false; // The storage does not answer: what was shown stays.
    }
  }
  /** Acts on the storage, or says that it does not answer. Then every form hears of it. */
  async function act(action: () => unknown, before = "") {
    let failure = "";
    try {
      await action();
    } catch {
      failure = before + failed;
    }
    wake();
    // Last: this window may have stored its own words meanwhile, and says so.
    if (failure) update({ notice: failure });
  }
  /** Whether a draft is still there. */
  function listed({ id }: Draft) {
    refresh();
    return state.others.some((other) => other.id === id);
  }
  /** Stores the words of this window. */
  function keep(notice = "") {
    try {
      const item = store.save(localStorage, { ...state, id: `${here}.${crypto.randomUUID()}` }, state.own);
      // A former one that the device did not remove goes with the next words.
      update({ own: [item, ...state.own.filter((former) => store.holds(localStorage, former))], device: "holds", notice: notice || "Brouillon enregistré sur cet appareil." });
    } catch {
      update({ device: "refused" });
      // These very words may be stored already, by this window or by one that is closed.
      const own = store.copies(localStorage, state).filter((item) => mine(item) || state.own.some(({ id }) => id === item.id));
      if (own.length) update({ own, device: "holds" });
    }
  }
  /** Turns to the last version. A blank form drops the request of the former one; words that were begun for it go on with it. */
  function open(scope: Scope) {
    latest = scope;
    if (store.isBlank(state.input) && JSON.stringify(state.scope) !== JSON.stringify(scope)) update({ scope, input: store.empty, attempt: null });
    reread();
  }
  function change(patch: Partial<Input>, scope = state.scope) {
    const { device } = state;
    const own = state.own.filter(mine); // What another window stored is no former version of other words: a third one may show it.
    update({ scope, input: { ...state.input, ...patch }, own, attempt: null, notice: "" });
    void act(() => {
      if (!store.isBlank(state.input)) return keep();
      update({ scope: latest, own: [], device: "holds" });
      // An emptied field has no draft. Words that the device had refused never took the place of the former ones, which stay among the drafts.
      if (device === "holds") store.forget(localStorage, own);
    });
  }
  /** Goes on with a stored draft, at once; the words that were here stay among the drafts. Copies whose window is closed give their place to the one of this window. */
  function restore(draft: Draft) {
    return act(async () => {
      if (!listed(draft)) return update({ notice: gone });
      if (unsaved[state.device]) return update({ notice: "Videz-la avant d’en restaurer un autre." });
      const copies = store.copies(localStorage, draft); // Before the locks: a window that opens meanwhile may show its own.
      const { scope, input, key } = draft;
      update({ scope, input, key, own: copies.filter(mine), attempt: null, notice: "Brouillon restauré. Vérifiez-le avant de l’envoyer." });
      keep(state.notice);
      list(); // This one leaves it at once.
      const held = (await navigator.locks?.query().catch(() => null))?.held;
      const closed = copies.filter(({ id }) => held && !id.startsWith(".") && !held.some(({ name }) => id.startsWith(`${name}.`)));
      if (state.device === "lost" || !store.same(state, draft)) return; // Sent or deleted since, or others were written.
      update({ own: [...state.own, ...closed] }); // `refresh` stores these words in the place of them.
    });
  }
  /** Deletes a stored draft. */
  function discard(draft: Draft) {
    return act(() => {
      if (!listed(draft)) return update({ notice: gone });
      store.forget(localStorage, [], draft);
      update({ notice: "Brouillon supprimé." });
    });
  }
  /** Deletes the words of this window. */
  function erase() {
    return act(() => {
      store.forget(localStorage, state.own, state);
      update(start("Brouillon supprimé."));
    });
  }
  /**
   * Sends these words, which go away once the server accepted this request, unless
   * others are written or sent since. The same request has the same key, whichever
   * window sends it again: the server then does nothing more.
   */
  async function send<Request extends object, Answer>(request: (input: Input) => Request, post: (request: Request & { idempotencyKey: string }) => Promise<Answer>) {
    const { scope, input, key } = state;
    const attempt: Attempt<Scope> = { latest };
    let answer: Answer;
    update({ attempt });
    try {
      const body = request(store.clean(input));
      attempt.id = `${key}.${await digest(new TextEncoder().encode(JSON.stringify(body)))}`;
      answer = await post({ ...body, idempotencyKey: attempt.id });
    } catch (error) {
      if (state.attempt === attempt) update({ attempt: { ...attempt, error } });
      throw error;
    }
    const current = state.attempt?.id === attempt.id;
    const own = current ? state.own : [];
    const blank = store.isBlank(input);
    if (current) update(start(blank ? "" : "Ce brouillon a été envoyé."));
    if (!blank) await act(() => store.forget(localStorage, own, { scope, input, key }), "Envoi reçu. ");
    return answer;
  }

  return {
    read: () => state,
    subscribe(view: () => void) {
      views.add(view);
      return () => views.delete(view);
    },
    open,
    /** A form that is not shown has nothing to learn, unless its words are still to be stored. */
    hear: () => (views.size > 0 || waits()) && reread(),
    actions: { change, restore, discard, erase, send },
  };
}

/** A form whose words stay on this device until they are sent. */
export function useLocalDraft<Scope extends object, Input extends object>(store: DraftStore<Scope, Input>, latest: Scope) {
  const target = store.target(latest);
  if (!forms.has(target)) forms.set(target, createForm(store, latest));
  const form: Form<Scope, Input> = forms.get(target)!;
  useLayoutEffect(() => form.open(latest), [form, JSON.stringify(latest)]); // Before anything is done on the page that shows it.
  const { own, device, notice, attempt, ...shown } = useSyncExternalStore(form.subscribe, form.read);
  return {
    ...shown,
    notice: [unsaved[device], notice].filter(Boolean).join(" "),
    failure: attempt?.error ? attempt : null,
    // What is deleted is always what is shown.
    deletable: device === "holds" && own.length > 0,
    ...form.actions,
  };
}
