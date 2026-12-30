/** Where the native side keeps the access token of a server. */
export type CredentialStore = { provider: string; message: string };

/** True when the session has no keyring: the token is in a private file. */
export function isTokenInClear(store?: CredentialStore) {
  return store?.provider === "private-file";
}

export function tokenPlace(store?: CredentialStore) {
  return isTokenInClear(store)
    ? "Le jeton est dans un fichier privé de cet ordinateur, non chiffré : cette session n’a pas de coffre de mots de passe."
    : "Le jeton reste dans le coffre du système.";
}
