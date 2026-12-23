# Registre de livraison de l'interface

Ce que Web et Desktop livrent, les contrats dont ils dépendent et leurs limites.
Les fiches de [pages](01-pages.md) et d'[expérience](02-experience.md) sont des
spécifications : une capacité décrite n'est livrée que si ce registre le dit.
État général : [état courant](../../STATUS.md).

## 1. Surfaces actives

- Web : `apps/studio-web/src/main.tsx` monte `app/WebApp.tsx`.
- Desktop : `apps/studio-desktop/src/main.tsx` monte `app/DesktopApp.tsx` ;
  `app/ProjectFrame.tsx` route les projets complets et limités.
- Composants partagés : `packages/ui/src/collab`, `team`, shell et primitives.
  Les contrats et composants `native-*` encore référencés ne sont pas tous
  supprimables : certains servent aux accès limités et aux tests spécialisés.
- Les fichiers publiés ont un aperçu distant autorisé du texte UTF-8 jusqu'à
  1 Mio. Image Lens est au catalogue, mais les octets d'image ne sont pas encore
  rendus dans cet aperçu ; l'interface présente un repli explicite.

La présence d’une route ou d’un composant ne remplace pas la recette du parcours.

## 2. Contrats dont dépend l'interface

| Besoin UX | État actuel | Garde-fou / reste |
| --- | --- | --- |
| Projets par nom | Catalogue V3 paginé autorisé et filtré par contexte, raccordé Web/Desktop | Curseur lié au compte et au contexte ; capacités du projet pour résoudre son contexte sur lien direct |
| Créer un projet serveur | Entreprise par défaut ; organisations et personnel activables indépendamment ; Layer vide et pins initiaux atomiques | Propriétaire du projet distinct de l'administration de l'organisation ; réessai exact idempotent |
| Équipes d'organisation | Annuaire partagé et affectation de rôle par projet | Membres limités à l'organisation ; changements atomiques dans les projets liés ; anciennes équipes conservées |
| Connaître la personne | whoami fournit identité et instance_administrator | Ne pas déduire les droits du kind ; administration indépendante des droits du projet |
| Actions autorisées | Réponse de capacités L0 dérivée des prédicats serveur | Indices UI ; contrôle serveur conservé à chaque mutation |
| Inviter une personne | Sélection par nom dans les comptes de l’instance (admin) ou membres de l’organisation | Pas d’annuaire général de projet ; référence technique en repli |
| Mot de passe | Formulaire Web raccordé ; invalidation des jetons et reconnexion | Pas d’édition de nom/avatar ; Desktop gère la connexion appareil et les jetons |
| Invitations et activité | Inbox globale d’invitations et notifications du projet | Pas d’agrégation globale des notifications |
| Aperçus distants | Texte UTF-8 publié via chemin exact autorisé et viewer de lens isolé | 1 Mio ; image binaire et formats non textuels en repli ; droits revérifiés avant réponse |
| Import/export Git Desktop | Commande Tauri structurée et assistant, via le pont existant | Aperçu lié à Operation/View ; export bare vers dossier neuf ; reprise d'un export par la CLI |
| Thèmes et polices | Sombre/clair/système, préférence précoce, Audiowide et polices locales | Contraste exhaustif et autres plateformes non qualifiés par une capture |

La sélection de personnes reste bornée aux annuaires autorisés ; un identifiant
technique n'est jamais remplacé par un nom inventé.

Pour chaque complément : documenter contrat, limites, erreurs, pagination, droits,
invalidation et versionnement. Pas de liste reconstruite en scannant des IDs ni
d'API qui expose des projets/identités hors du périmètre autorisé. Les capacités
affichées sont une aide d'interface et peuvent devenir périmées entre deux requêtes.

## 3. Livré par lot

| Lot | Pages | Où |
| --- | --- | --- |
| L0 Contrats | Catalogue, capacités, identité | [Contrat](../../contracts/ui-catalog-and-capabilities.md) |
| L1 Fondations | Tokens, thèmes, polices locales, shell, composants | `packages/ui/src/foundation`, `shell`, `components` |
| L2 Entrée | P01–P04, P18–P20 | Pages des deux applications |
| L3 Travail local | P05, P08–P11, P17, P23, projets limités compris | `apps/studio-desktop/src` |
| L4 Collaboration | P06, P07, P12–P14 | `packages/ui/src/collab` |
| L5 Équipe et administration | P15–P17, P21 | `packages/ui/src/team` |
| L6 Git et finitions | P22, `collab` et `team` dans Desktop | `apps/studio-desktop/src` |
| Projets et lenses | Création de projet, contextes, lenses par projet | [Contextes](../../contracts/project-contexts.md), [lenses](../../contracts/lens-distribution-v1.md) |

`NativeProjectFiles` et `NativeScopedReviews` restent propres aux projets à accès
limité : ils ont leurs contrats, que les composants partagés n'ont pas.

## 4. Limites

### Travail, revues et contenu

- **Message de capture** (maquette P05) : le moteur n’en porte pas. Une Step est
  adressée par son contenu et le résumé d’Operation reste local au poste. La page
  Changements l’annonce et renvoie vers les repères/versions nommés. Ajouter un
  message partagé demande un contrat (observation ou métadonnée publiée) à décider.
- **Intégrer une revue depuis le Web** (P13) : aucune route ; l’intégration est une
  transaction publiée depuis Desktop sur le Layer cible. Le bouton « Intégrer » reste
  visible, distinct d’« Approuver », désactivé avec cette raison.
- **Décisions sur une version ancienne** : le serveur refuse approbation et demande de
  modifications quand la version date d’avant un changement de droits ou de protection
  (`review_decision_not_current`) ; la revue l’annonce et propose une nouvelle version.
  Les décisions de l’auteur ne comptent pas sans auto-approbation, ce que le client ne
  peut pas savoir (protection lisible par les administrateurs seulement).
- **Noms des personnes** (P07/P12/P13) : pas d’annuaire lisible par un membre. Seul
  « Vous » est nommé ; les autres restent « Autre compte », identifiant en détails.
  Les participants d’une proposition se saisissent encore par référence (champ avancé).
- **Aperçus de fichiers** (P06) : le texte UTF-8 publié jusqu'à 1 Mio est lu
  par un transport lié au chemin exact et aux droits, puis affiché par une lens
  ou en repli. Un contenu interdit ne fournit ni octets ni aperçu. Image binaire
  et fichiers plus grands restent sans aperçu de contenu.
- **Validations** (P13) : l’API liste toutes les exécutions du projet par pages ; le
  filtre « Capture proposée » porte sur les pages chargées et le dit.
- **Accès limité** : l’historique complet est refusé par le serveur (403) ; la page
  l’explique sans requête. Le scénario natif correspondant exige les clients partagés
  (Desktop Tauri pour appliquer une politique de chemins) : clients partagés ou
  option `LAYRS_NATIVE_WEB_RESTRICTED=1`.
- **Capture P08 Web** : pas de route de détail ; lecture de l’historique ancré sur la
  capture (une entrée). Restauration réservée à Desktop.
- **Lien profond Web** : le nom vient du catalogue du compte, sur cinq pages au
  plus ; la référence sert de repli.

### Équipe, accès et administration

- **Règle de fichier = règles personnalisées.** Toute politique ajoutée hors
  équipes/rôles (exception de fichier incluse) fait passer le projet en mode
  personnalisé : rôles, équipes et invitations sont suspendus jusqu’au retour à
  la politique gérée, qui retire ces règles. L’aperçu l’annonce ; combiner
  équipes et exceptions de fichiers demande un contrat serveur.
- **Transport de politique Web côté client.** Le serveur n’offre pas d’aperçu de
  politique : le Web construit la transaction (identités BLAKE3/JCS vérifiées
  contre `layrs-sync`) ; le serveur recalcule tout et reste seul juge. Sans
  journal durable côté Web, une réponse perdue se reprend en réessayant le même
  aperçu tant que la page reste ouverte.
- **Droits d’autrui calculés.** Les droits d’une autre personne sont expliqués à
  partir des règles lues ; seuls vos propres droits sont confirmés par la
  projection du serveur. Les règles ne sont lisibles que par les administrateurs.
- **Recette CI par référence.** Le serveur ne renvoie pas le contenu de la
  recette : modifier une protection avec validation automatique exige de
  recoller la recette exacte (annoncé dans le formulaire).
- **Sélection de personnes.** Pas d’annuaire borné pour un administrateur de
  projet : membres de l’organisation par nom, sinon identifiant technique en
  repli. Une invitation reçue pour un projet encore inaccessible n’affiche pas
  son nom. Un webhook désactivé ne se réactive pas.
- **Desktop.** Les mutations et aperçus de politique prennent le verrou de travail
  du dossier.

## 5. Idées non prévues

Regroupement global de notifications, assignation de revues, mentions, édition de
profil et d'avatar, galerie d'assets plus riche, aperçu d'autres formats. Chacune
demande son contrat produit.

## 6. Vérifier un changement

- Couvrir le comportement, pas les classes CSS : droits revérifiés par le serveur,
  réponse tardive ignorée, saisie gardée après une erreur, double envoi.
- Rejouer le parcours réel concerné (Web HTTPS ou Tauri) sur des données
  jetables, puis regarder la page en sombre et en clair, à 1440 px et dans une
  petite fenêtre, au clavier seul. Une capture ne prouve pas les actions.
- Commandes : [guide de tests](../../development/testing.md).
