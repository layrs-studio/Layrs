# Travail ouvert

Liste des travaux et des qualifications ouverts. Un point terminé est retiré de
cette page. Le Store et le moteur sont décrits en anglais, comme leur code.

## Qualification et distribution

Neuf critères restent à fermer avant une distribution :

1. **Fusion, plateformes** : Windows et Linux x86_64 sont qualifiés. macOS et
   les autres architectures sont refusés à l'exécution.
2. **Fusion, identités** : mêmes octets et mêmes identifiants pour tous les
   profils visés. Acquis pour Text et Code sous Windows et Linux.
3. **Budgets de performance** : les mesures locales existent, pas les
   répétitions sur un environnement stable ni les seuils. Le
   [comparateur](../benchmarks/README.md) ne remplace pas cette calibration.
4. **Incidents** : disque plein sous Windows, WAL PostgreSQL sur un volume
   indépendant et panne électrique ne sont pas qualifiés.
5. **Runbooks** : aucun opérateur extérieur au développement ne les a suivis.
6. **Pilote** : trois à cinq personnes, encadrées.
7. **Machine vierge** : installer et désinstaller réellement le MSI.
8. **Installer, mettre à jour, récupérer** : acquis pour les archives Windows et
   Linux, pas pour le MSI.
9. **CI** : les contrôles requis sur toute la matrice supportée.

Les binaires publiés ne sont pas signés.

## Projections partielles

Le [contrat](../contracts/partial-projections.md) décrit ce qui existe. Restent :

- fusion avec plusieurs têtes ou plusieurs bases, et conflits structurels ;
- remplacement d'un fichier par un dossier, ou l'inverse, et édition de liens ;
- restauration d'un chemin historique inconnu de la projection : il faut
  l'observer, vérifier les droits actuels et le réserver avant de le créer ;
- capture de 4 Gio, plafond annoncé mais jamais mesuré ;
- durabilité après une coupure de courant sous Windows.

## Limites annoncées du moteur

- La synchronisation refuse les révisions de définition d'un Layer.
- La reprise durable d'un transfert ne couvre que l'encodage sans compression.
- Sous Windows, liens symboliques et mode exécutable ne sont pas matérialisés.
- Le pont Git refuse LFS, les sous-modules et les historiques non
  représentables. Voir son [README](../../crates/layrs-git-bridge/README.md).
- Pas de stockage S3, de GC en ligne, de suppression d'historique ni
  d'ordonnanceur CI hébergé.

## Interface

- Intégrer une revue depuis sa page : le bouton reste désactivé, car la page ne
  lie pas la publication à la capture et au Layer exacts.
- Aperçus : texte UTF-8 jusqu'à 1 Mio. Pas d'image binaire.
- Une lens avec un composant `analyzer` n'est pas installable. Le worker
  JavaScript n'a pas de quota dur de mémoire. Un client hors ligne apprend une
  révocation à la reconnexion.
- Les règles de fichiers ne se combinent pas avec la gestion par équipes et
  rôles.
- Pas d'écran pour un membre d'organisation sans projet, ni d'annuaire lisible
  par tous les membres.
- La création du lien distant vérifie le dossier après le réseau, mais pas
  contre un processus local malveillant qui le remplace juste après.
- Bascule du mode des organisations : ni la concurrence forcée ni la
  pause/reprise des webhooks n'ont de test dédié.
- `layrs room` n'a pas de guide utilisateur : seuls l'[ADR 0025](../decisions/0025-rooms.md)
  et l'aide de la commande le décrivent.

## Store format 8

Before it becomes the default ([ADR 0029](../decisions/0029-store-format-8.md),
details in [store-format-8.md](store-format-8.md)):

- `layrs store convert` from formats 5, 6 and 7. It checks each former receipt's
  id and digest against its row before it writes the compact one.
- Freeze schema v4 and packs v4, then change what `init` creates.
- History keys of 16 bytes: an escape to full keys, or a secret per Store,
  checked where the default changes.
- Measure the size at 10,000 Steps, a received Store of many Steps, and the time
  `VACUUM` holds the lock on a large Store. `VACUUM INTO` with a journaled swap
  is the alternative.
- Missing tests: a block replaced in the file, a sequence reused after a stop
  between content and commit, the horizon with the batch's own Operation, a
  damaged history block, paging across a consolidation, many observations.
- Wide folders: Tree deltas in packs (draft 13), after a prototype. Packs grow
  faster than git's at 99,000 files.

## Store and engine

- `layrs store repair`, and a state for a pack declared lost (the column
  `lost_at_ms` is reserved and never set).
- Make `fsck` decode every replay receipt, and raise its default budget, which
  is exceeded near 100,000 files.
- Check the free space before a large write, and decode large binary Trees as a
  stream.
- Desktop and Studio Web do not start maintenance; only the CLI does.
- `consolidation_due` counts the skipped packs, so a batch may open the CAS for
  nothing.
- `OperationDag::from_history` refuses some valid integration orders. Bounded
  admission avoids it; the complete resolver does not.
- The merge loader stops at 10,000 ancestor Steps.
- Direct fast-forward: bound the open files, use the index proofs in the
  precheck, reuse prepared files between retries, add fault points.
- One index per Worktree instead of the change index and the status view
  (council s22).
- Incremental Room capture, only with an observer proven complete
  (council s7 Q2).
- `diff`, `revert`, `replay` and `squash` of old Steps take 5 to 19 s at 99,000
  files.
- Retry a rename refused by Windows with error 5.
