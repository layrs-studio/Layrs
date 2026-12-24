# État courant de Layrs

Cette page dit ce qui est livré, ce qui ne l'est pas et où le lire. Elle ne
garde ni journal ni résultat daté : les anciens états sont dans
l'[archive](archive.md).

**Étape en cours** : qualification de distribution. Essai sur machine vierge,
pilote humain encadré et critères externes sont dans le
[travail ouvert](plans/open-work.md).

## Livré

### Moteur natif

- Captures immuables, restauration, Layers, fusion avec conflits persistants,
  historique, repères et versions, réécriture. Voir les
  [parcours natifs](native-workflows.md) et le
  [modèle SCM](architecture/scm-v1-target.md).
- Une seule implémentation, `layrs-client-core`, pour la CLI et Desktop.
- `init` crée un Store au format 5. Les formats 6, 7 et 8, compacts, se
  demandent avec `LAYRS_STORE_FORMAT`. Le format 8 est un brouillon : un Store
  d'un brouillon antérieur est refusé. Voir les ADR
  [0028](decisions/0028-store-compact.md) et
  [0029](decisions/0029-store-format-8.md).
- `layrs maintenance` regroupe les packs. La CLI et Desktop la lancent aussi en arrière-plan.

### Espaces de travail

- Worktrees partageant un Store, et Rooms (`layrs room`), physiques par défaut.
  Une Room virtuelle demande Windows et un volume NTFS local.
  Voir l'[ADR 0025](decisions/0025-rooms.md).
- Checkouts limités aux chemins autorisés, familles partagées hors ligne,
  revues par chemins. Voir le [guide](../deploy/selfhost/PARTIAL-CHECKOUTS.md)
  et le [contrat](contracts/partial-projections.md).
- Reprise après interruption :
  [runbook](runbooks/worktrees-offline-recovery.md).

### Serveur, Web et Desktop

- Synchronisation V3 transactionnelle, téléchargements repris, droits par
  équipe, rôle et chemin, revues, versions, preuves CI, webhooks, sauvegarde et
  restauration. Voir l'[auto-hébergement](../deploy/selfhost/README.md).
- Web et Desktop partagent navigation, collaboration et administration. Le
  détail par lot est dans le
  [registre de livraison](design/redesign/03-delivery.md).
- Une installation représente une entreprise. Organisations multiples et projets
  personnels sont deux options indépendantes, inactives par défaut, et la
  bascule mono/multi se fait depuis l'administration. Voir le
  [contrat des contextes](contracts/project-contexts.md).
- Lenses : un administrateur installe des paquets vérifiés, chaque projet épingle
  une version, et Web comme Desktop chargent les composants à la demande. Voir
  le [guide](guides/projects-and-lenses.md) et le
  [contrat](contracts/lens-distribution-v1.md).
- Pont Git : import et export depuis la CLI et Desktop. Voir son
  [README](../crates/layrs-git-bridge/README.md).

## Limites à connaître

- Approuver une revue ne l'intègre pas. Le bouton d'intégration de la page de
  revue reste désactivé : elle ne lie pas la publication à la capture et au Layer
  exacts. Passer par la synchronisation Desktop.
- Les aperçus distants montrent le texte UTF-8 jusqu'à 1 Mio, pas les images.
- Une exception de fichier fait passer le projet en règles personnalisées :
  équipes et rôles sont suspendus jusqu'au retour à la politique gérée.
- Un client hors ligne n'apprend une révocation qu'à la reconnexion.
- La création du lien distant refuse d'écraser un lien existant, mais ne protège
  pas contre un processus local malveillant qui remplace le dossier juste après
  la dernière vérification.
- Windows et Linux x86_64 seulement. Les binaires ne sont pas signés.

La liste complète est dans le [travail ouvert](plans/open-work.md).

## Vérifier

Les commandes sont dans le [guide de tests](development/testing.md), leur portée
dans la [matrice](development/test-matrix.md). Une réussite locale ne prouve ni
la CI distante, ni l'installation du MSI, ni une autre plateforme.
