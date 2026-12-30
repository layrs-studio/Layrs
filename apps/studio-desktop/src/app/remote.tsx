import { createContext, useCallback, useContext, useEffect, useMemo, useRef, useState, type ReactNode } from "react";
import { nativeRemote } from "../tauri";
import { isTokenInClear, tokenPlace, type CredentialStore } from "./credentialStore";
import { explainError, type ErrorContext } from "./errors";
import {
  lastOrigin,
  normalizeOrigin,
  rememberAuthority,
  rememberOrigin,
  rememberedAuthority,
  rememberedOrigin,
  type ActivityEntry,
  type ActivityKind,
} from "./serverMemory";
import { changedFolder, describeFailure, describeSuccess, useTransfers, type Notice, type OperationReply, type Transfer } from "./transfers";

export type RemoteAction = { action: string; [key: string]: unknown };
export type RemoteIdentity = { root: string; origin: string; principalId: string };

export type Session =
  | { state: "none" }
  | { state: "unknown" }
  | { state: "checking" }
  | { state: "connected"; principalId: string; displayName?: string; credentialStore?: CredentialStore }
  | { state: "signedOut"; reason?: string }
  | { state: "unreachable"; reason: string };

export type Login = {
  userCode: string;
  verificationUri: string;
  expiresAt: number;
  interval: number;
  status: "waiting" | "checking" | "expired" | "refused";
  error?: string;
};

type Reply = OperationReply & {
  status?: string;
  principalId?: string;
  principal_id?: string;
  display_name?: string;
  credentialStore?: CredentialStore;
  userCode?: string;
  verificationUri?: string;
  expiresIn?: number;
  interval?: number;
};

type OperateSpec = {
  kind: ActivityKind;
  label: string;
  /** Label of the foreground lock while it runs. */
  busy: string;
  context: ErrorContext;
  cancellable?: boolean;
  /** Keeps the preferences of the folder it made, before that folder opens. */
  remember?: () => void;
};

const connectedAs = (reply: Reply): Session => ({
  state: "connected",
  principalId: reply.principalId || reply.principal_id || "",
  displayName: reply.display_name || undefined,
  credentialStore: reply.credentialStore,
});

type RemoteApi = {
  root: string;
  origin: string;
  /** True for limited-access folders, bound to the server that issued them. */
  fixed: boolean;
  authority: string;
  session: Session;
  /** Changes whenever the authenticated identity may have changed. */
  epoch: number;
  login: Login | null;
  transfer: Transfer | null;
  activity: ActivityEntry[];
  notice: Notice | null;
  clearNotice: () => void;
  chooseServer: (origin: string) => void;
  bindOrigin: (origin: string) => void;
  saveAuthority: (pem: string) => void;
  check: () => Promise<void>;
  startLogin: () => Promise<void>;
  pollLogin: () => Promise<void>;
  cancelLogin: () => void;
  logout: () => Promise<void>;
  /** Server operation under the foreground lock, recorded in the activity log. */
  operate: <T extends Reply>(spec: OperateSpec, action: RemoteAction) => Promise<T | null>;
  /** Records an operation driven by another lock owner (limited access). Rethrows failures. */
  track: <T>(spec: Pick<OperateSpec, "kind" | "label" | "context">, work: () => Promise<T>, describe: (result: T) => Pick<Notice, "tone" | "title" | "body"> & { unconfirmed?: boolean }) => Promise<T>;
  cancelTransfer: () => Promise<void>;
  /** Raw authenticated call for embedded team surfaces. */
  transport: <T>(action: RemoteAction, identity?: RemoteIdentity) => Promise<T>;
};

const RemoteContext = createContext<RemoteApi | null>(null);

export function useRemote() {
  const value = useContext(RemoteContext);
  if (!value) throw new Error("useRemote must be used inside <RemoteProvider>");
  return value;
}

/** Per-folder server connection, transfers and their activity log. */
export function RemoteProvider({
  root,
  acquire,
  release,
  onChanged,
  announceConnection = false,
  children,
}: {
  root: string;
  acquire: (label: string) => boolean;
  release: () => void;
  /** Called after an operation that changed a local folder (its root). */
  onChanged: (root: string) => void;
  /** A folderless connection flow can still refresh the global catalogue. */
  announceConnection?: boolean;
  children: ReactNode;
}) {
  const [origin, setOrigin] = useState(() => rememberedOrigin(root) || lastOrigin());
  const [fixed, setFixed] = useState(false);
  const [authority, setAuthority] = useState(() => rememberedAuthority(rememberedOrigin(root) || lastOrigin()));
  const [session, setSession] = useState<Session>(() => ((rememberedOrigin(root) || lastOrigin()) ? { state: "unknown" } : { state: "none" }));
  const [epoch, setEpoch] = useState(0);
  const [login, setLogin] = useState<Login | null>(null);
  const [notice, setNotice] = useState<Notice | null>(null);
  const generation = useRef(0);
  const inFlight = useRef(false);
  const polling = useRef(false);
  const config = useRef({ root, origin, authority });
  config.current = { root, origin, authority };

  // A folder provider can disappear while its session check is still pending.
  // Ignore that reply so an older folder cannot switch the global catalogue.
  useEffect(() => () => {
    generation.current++;
    polling.current = false;
  }, []);

  const call = useCallback(<T,>(action: RemoteAction, target = config.current, expectedPrincipalId?: string) => {
    return nativeRemote<T>(target.root, { origin: target.origin, caPem: target.authority || null, expectedPrincipalId, action });
  }, []);

  const { transfer, activity, begin, cancel } = useTransfers(root);

  const invalidate = useCallback(() => {
    generation.current++;
    polling.current = false;
    setEpoch((value) => value + 1);
  }, []);

  /** Tells the page without a folder which server and session this one has now. */
  const announce = useCallback(
    (checked?: Session) => {
      if (root || announceConnection) window.dispatchEvent(new CustomEvent("layrs-remote-changed", { detail: { origin: config.current.origin, session: checked } }));
    },
    [root, announceConnection],
  );

  const check = useCallback(async () => {
    const target = config.current;
    if (!target.origin) {
      setSession({ state: "none" });
      return;
    }
    const version = generation.current;
    setSession({ state: "checking" });
    let next: Session;
    try {
      next = connectedAs(await call<Reply>({ action: "whoami" }, target));
    } catch (cause) {
      const explained = explainError(cause, "session");
      next = explained.signedOut ? { state: "signedOut" } : { state: "unreachable", reason: explained.detail };
    }
    if (version !== generation.current) return;
    setSession(next);
    if (next.state === "connected") rememberOrigin(target.root, target.origin);
    announce(next);
  }, [call, announce]);

  /** Another server or another certificate: every earlier answer is void. */
  const connectTo = useCallback(
    (origin: string, authority: string) => {
      // Callers may start a login right away, before the next render.
      config.current = { ...config.current, origin, authority };
      invalidate();
      setOrigin(origin);
      setAuthority(authority);
      setSession(origin ? { state: "unknown" } : { state: "none" });
    },
    [invalidate],
  );

  const chooseServer = useCallback(
    (value: string) => {
      const next = normalizeOrigin(value);
      if (fixed || next === config.current.origin) return;
      connectTo(next, rememberedAuthority(next));
      setLogin(null);
      setNotice(null);
      announce();
    },
    [fixed, connectTo, announce],
  );

  const bindOrigin = useCallback(
    (value: string) => {
      const next = normalizeOrigin(value);
      setFixed(true);
      if (next === config.current.origin) return;
      connectTo(next, rememberedAuthority(next));
      setLogin(null);
    },
    [connectTo],
  );

  const saveAuthority = useCallback(
    (pem: string) => {
      const { origin } = config.current;
      rememberAuthority(origin, pem);
      connectTo(origin, pem.trim() ? pem : "");
      announce();
    },
    [connectTo, announce],
  );

  // Read-only session check whenever the server or its certificate changes.
  useEffect(() => {
    if (session.state === "unknown" && config.current.origin) void check();
  }, [session.state, check]);

  // The unbound catalogue follows server and account changes made in a folder flow.
  useEffect(() => {
    if (root || announceConnection) return;
    const update = (event: Event) => {
      const { origin: next, session: checked } = (event as CustomEvent<{ origin?: string; session?: Session }>).detail ?? {};
      if (!next) return;
      if (next !== config.current.origin) return chooseServer(next);
      const authority = rememberedAuthority(next);
      if (authority !== config.current.authority) return connectTo(next, authority);
      invalidate();
      // The folder has just asked the same server with the same token: same answer.
      if (checked) setSession(checked);
      else void check();
    };
    window.addEventListener("layrs-remote-changed", update);
    return () => window.removeEventListener("layrs-remote-changed", update);
  }, [root, announceConnection, chooseServer, connectTo, invalidate, check]);

  const startLogin = useCallback(async () => {
    const target = config.current;
    if (!target.origin || inFlight.current) return;
    inFlight.current = true;
    invalidate();
    setNotice(null);
    setSession({ state: "signedOut" });
    try {
      const reply = await call<Reply>({ action: "startLogin" }, target);
      rememberOrigin(target.root, target.origin);
      setLogin({
        userCode: reply.userCode ?? "",
        verificationUri: reply.verificationUri ?? "",
        expiresAt: Date.now() + Math.max(30, reply.expiresIn ?? 600) * 1000,
        interval: Math.max(5, reply.interval ?? 5),
        status: "waiting",
      });
    } catch (cause) {
      const explained = explainError(cause, "login");
      setNotice({ tone: "danger", title: explained.title, body: explained.body, detail: explained.detail });
      setSession({ state: "unreachable", reason: explained.detail });
    } finally {
      inFlight.current = false;
    }
  }, [call, invalidate]);

  const pollLogin = useCallback(async () => {
    if (polling.current) return;
    const pending = login;
    if (!pending || pending.status === "expired" || pending.status === "refused") return;
    if (Date.now() > pending.expiresAt) {
      setLogin({ ...pending, status: "expired" });
      return;
    }
    polling.current = true;
    const version = generation.current;
    setLogin((value) => value && { ...value, status: "checking", error: undefined });
    try {
      const reply = await call<Reply>({ action: "pollLogin" });
      if (version !== generation.current) return;
      if (reply.status === "authorized") {
        setLogin(null);
        setEpoch((value) => value + 1);
        setSession(connectedAs(reply));
        setNotice({ tone: isTokenInClear(reply.credentialStore) ? "warning" : "success", title: "Connexion autorisée.", body: tokenPlace(reply.credentialStore) });
        rememberOrigin(config.current.root, config.current.origin);
        announce();
        void check();
      } else {
        setLogin((value) => value && { ...value, status: "waiting", interval: Math.max(value.interval, reply.interval ?? value.interval) });
      }
    } catch (cause) {
      if (version !== generation.current) return;
      const detail = String(cause);
      setLogin((value) =>
        value && {
          ...value,
          status: /expired/i.test(detail) ? "expired" : /denied|refus/i.test(detail) ? "refused" : "waiting",
          error: explainError(cause, "login").detail,
        },
      );
    } finally {
      if (version === generation.current) polling.current = false;
    }
  }, [call, check, login, announce]);

  // Bounded automatic check at the interval requested by the server.
  useEffect(() => {
    if (!login || login.status !== "waiting" || login.error) return;
    const delay = Math.min(Math.max(login.expiresAt - Date.now(), 0), login.interval * 1000);
    const timer = window.setTimeout(() => void pollLogin(), delay);
    return () => window.clearTimeout(timer);
  }, [login, pollLogin]);

  const cancelLogin = useCallback(() => {
    generation.current++;
    polling.current = false;
    setLogin(null);
  }, []);

  const logout = useCallback(async () => {
    if (inFlight.current) return;
    inFlight.current = true;
    try {
      await call({ action: "logout" });
      invalidate();
      setSession({ state: "signedOut" });
      announce();
      setNotice({ tone: "info", title: "Session révoquée.", body: "Le jeton de cet ordinateur a été supprimé." });
    } catch (cause) {
      const explained = explainError(cause, "session");
      setNotice({ tone: "danger", title: "La déconnexion n’a pas abouti.", body: "Le jeton est conservé pour réessayer la révocation.", detail: explained.detail });
    } finally {
      inFlight.current = false;
    }
  }, [call, invalidate, announce]);

  const track = useCallback<RemoteApi["track"]>(
    async (spec, work, describe) => {
      const finish = begin({ ...spec, origin: config.current.origin });
      setNotice(null);
      try {
        const result = await work();
        const { unconfirmed, ...described } = describe(result);
        finish(unconfirmed ? "unconfirmed" : "success", described.title, "Terminé");
        setNotice(described);
        return result;
      } catch (cause) {
        const failure = describeFailure(cause, spec.context);
        finish(failure.outcome, failure.notice.title, failure.lastStep);
        setNotice(failure.notice);
        throw cause;
      }
    },
    [begin],
  );

  const operate = useCallback<RemoteApi["operate"]>(
    async <T extends Reply>(spec: OperateSpec, action: RemoteAction) => {
      const target = { ...config.current };
      if (!target.origin || inFlight.current || session.state !== "connected") return null;
      const expectedPrincipalId = session.principalId;
      if (!acquire(spec.busy)) return null;
      inFlight.current = true;
      setNotice(null);
      const transferId = spec.cancellable ? crypto.randomUUID() : null;
      const finish = begin({ ...spec, origin: target.origin, transferId });
      let result: T | null = null;
      try {
        const request = transferId ? { ...action, action: `${action.action}Cancellable`, transferId } : action;
        const reply = await call<T>(request, target, expectedPrincipalId);
        if (reply.receipt && reply.receipt.status !== "applied")
          throw new Error(
            "Publication refusée. Recevez la vue actuelle, puis vérifiez les droits, les protections et les têtes avant un nouvel essai.",
          );
        const notice = describeSuccess(action.action, reply);
        finish("success", notice.title, "Terminé");
        setNotice(notice);
        spec.remember?.();
        result = reply;
      } catch (cause) {
        const failure = describeFailure(cause, spec.context);
        if (failure.signedOut) {
          invalidate();
          setSession({ state: "signedOut" });
        }
        finish(failure.outcome, failure.notice.title, failure.lastStep);
        setNotice(failure.notice);
      } finally {
        inFlight.current = false;
        release();
      }
      const changed = result && changedFolder(action, result, target.root);
      if (changed) onChanged(changed);
      return result;
    },
    [acquire, begin, call, invalidate, onChanged, release, session],
  );

  const cancelTransfer = useCallback(() => cancel((transferId) => call({ action: "cancelTransfer", transferId })), [call, cancel]);

  const transport = useCallback(<T,>(action: RemoteAction, identity?: RemoteIdentity) => {
    const target = config.current;
    if (identity && (target.root !== identity.root || target.origin !== identity.origin))
      return Promise.reject(new Error("remote_scope_changed: Recheck the Desktop session before continuing"));
    const expectedPrincipalId = identity?.principalId ?? (session.state === "connected" ? session.principalId : "");
    if (!expectedPrincipalId) return Promise.reject(new Error("Connectez-vous à cette instance."));
    return call<T>(action, target, expectedPrincipalId);
  }, [call, session]);

  const value = useMemo<RemoteApi>(
    () => ({
      root,
      origin,
      fixed,
      authority,
      session,
      epoch,
      login,
      transfer,
      activity,
      notice,
      clearNotice: () => setNotice(null),
      chooseServer,
      bindOrigin,
      saveAuthority,
      check,
      startLogin,
      pollLogin,
      cancelLogin,
      logout,
      operate,
      track,
      cancelTransfer,
      transport,
    }),
    [root, origin, fixed, authority, session, epoch, login, transfer, activity, notice, chooseServer, bindOrigin, saveAuthority, check, startLogin, pollLogin, cancelLogin, logout, operate, track, cancelTransfer, transport],
  );

  return <RemoteContext.Provider value={value}>{children}</RemoteContext.Provider>;
}
