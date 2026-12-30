import { accessLabels, accessLevel, applyPathChange, editablePathPolicy, pathAccess, withReplacedRules, type AccessLevel, type PathChange, type ReadPolicy } from "./access-model";
import type { PolicyRulesRead } from "./types";

const rank: Record<AccessLevel, number> = { none: 0, read: 1, write: 2 };

/** The rules that make `change`, and what they do to its path and to the other paths shown. */
export function planAccessChange(policies: ReadPolicy[], documents: PolicyRulesRead["policies"], change: PathChange, shownPaths: string[]) {
  const replaced = editablePathPolicy(policies, change.principalId);
  const rules = applyPathChange(documents.find((item) => item.policyId === replaced?.policyId)?.rules ?? null, change);
  const changed = withReplacedRules(policies, replaced?.policyId ?? null, rules);
  const level = (list: ReadPolicy[], path: string) => accessLevel(pathAccess(list, change.principalId, path));
  const before = level(policies, change.path);
  const after = level(changed, change.path);
  return {
    replaced,
    rules,
    before,
    after,
    reducing: rank[after] < rank[before],
    otherPaths: shownPaths.filter((path) => path !== change.path && level(policies, path) !== level(changed, path)).length,
  };
}

/** The effects of a planned change, in the words of its confirmation. */
export function describeAccessChange(plan: ReturnType<typeof planAccessChange>, { others, managed, own }: Pick<PathChange, "others"> & { managed: boolean; own: boolean }) {
  const { replaced, before, after, reducing, otherPaths } = plan;
  const s = otherPaths > 1 ? "s" : "";
  return [
    `Avant : ${accessLabels[before]}. Après : ${accessLabels[after]}.`,
    otherPaths
      ? `${otherPaths} autre${s} chemin${s} affiché${s} change${s && "nt"} aussi pour cette personne.`
      : "Aucun autre chemin affiché ne change pour cette personne.",
    replaced
      ? `La règle « ${replaced.label} » est remplacée ; ses autres personnes et chemins sont conservés.`
      : `Une nouvelle règle de fichiers est ajoutée ; pour les autres chemins, elle ${others === "allow" ? "conserve l’accès" : "interdit tout"}.`,
    managed &&
      "Le projet passera en règles personnalisées : les rôles, équipes et invitations seront suspendus jusqu’au retour à la gestion par équipes (Réglages → Avancé), qui retirerait aussi cette règle.",
    reducing && "La réduction interdit l’accès futur ; elle n’efface pas une copie déjà obtenue par la personne.",
    own && "Cette modification concerne votre propre accès.",
    "Le serveur refusera le changement si les règles ont été modifiées entre-temps.",
  ].filter((effect) => effect !== false);
}
