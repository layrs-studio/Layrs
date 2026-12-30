# Documents et outils retirés

Les plans terminés, journaux, mesures et passations ne sont plus dans l'arbre.
Le commit `6de0754` est le dernier qui contient ceux d'avant décembre 2026, avec le
code et les scripts retirés depuis.

```text
git ls-tree -r --name-only 6de0754 docs/plans
git show 6de0754:docs/plans/pme/journal/T8.md
git grep <mot> 6de0754 -- docs
```

Pour un fichier retiré plus tard, chercher le commit qui a retiré le fichier :
`git log --diff-filter=D --oneline -- <chemin>`, puis `git show <commit>^:<chemin>`.

Les versions longues de `docs/STATUS.md` et du registre de livraison y sont aussi.
Ces documents décrivent leur date, pas les sources actuelles. Un résultat ancien
ne qualifie pas une nouvelle version.

## Documents

| Retiré | Contenu | Ce qui fait foi maintenant |
| --- | --- | --- |
| `docs/plans/pme/` | huit plans, journaux T1 à T8 et partiels, mesures | [guides d'exploitation](../deploy/selfhost/README.md), [parcours natifs](native-workflows.md), [travail ouvert](plans/open-work.md) |
| `docs/plans/worktrees-partial-vfs*.md` | plans et checkpoints des Worktrees, des familles partagées et des placeholders | [contrat des projections partielles](contracts/partial-projections.md), [runbook](runbooks/worktrees-offline-recovery.md) |
| `docs/plans/worktrees-fast-switch-analysis-2026-11-03.md` | analyse avant les Rooms | [ADR 0025](decisions/0025-rooms.md) |
| `docs/design/redesign/04-qualification-l6.md` | recette locale du 5 octobre 2026 | [registre de livraison](design/redesign/03-delivery.md) |
| `docs/decisions/0026-cas-packs.md`, `0028-store-compact.md`, `council-log.md`, `docs/plans/store-format-6.md`, `store-format-8.md` (décembre 2026) | formats successifs du Store, journal de leurs revues | [ADR 0029](decisions/0029-store-format.md), [ADR 0025](decisions/0025-rooms.md) |
| `docs/continuation/worktrees-partial-vfs/` | preuves brutes, retirées plus tôt | présentes jusqu'au commit `31cfc4e` |

## Code et scripts

| Retiré | Rôle | Pour s'en resservir |
| --- | --- | --- |
| fournisseur de placeholders des checkouts partiels (décembre 2026) | jamais relié à un parcours produit | voir le [contrat](contracts/partial-projections.md#removed-placeholders-for-partial-checkouts) |
| `scripts/measure-worktrees.mjs` et son test, `scripts/measure-worktree-process.ps1`, `crates/layrs-store-local/examples/measure_worktree_audit.rs` | mesure des Worktrees | n'accepte qu'un Store de l'ancien format 2 : relancer depuis ce commit |
| `scripts/measure-native-volumes.mjs`, `scripts/measure-native-memory.ps1` | mesures locales de volume et de mémoire | relancer depuis ce commit |
| `scripts/test-git-public-pilot.mjs` | import et export d'un dépôt Git public | relancer depuis ce commit |

Extraire un script seul ne suffit pas toujours : `git worktree add <dossier>
6de0754` donne l'arbre complet et ses dépendances.
