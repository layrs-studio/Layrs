# Parcours natifs actuellement raccordés

Mis à jour le 6 octobre 2026. Les limites se trouvent
dans [l’état courant](STATUS.md) et le [registre de livraison](design/redesign/03-delivery.md).
Ce guide décrit les parcours disponibles dans les sources ; il ne constitue
pas une annonce de disponibilité générale.

## Navigation Desktop

Ouvrir un dossier depuis **Projets**. **Changements**, **Historique**, **Layers**,
**Versions** et **Réglages du projet** portent sur le travail local.
**Synchronisation** distingue publier, recevoir et reprendre une opération.

Après connexion au serveur, les projets complets donnent accès aux pages :

- **Revues** : proposition, discussion, versions exactes et validations.
- **Contenu publié** : fichiers, historique et versions du serveur.
- **Équipe** : membres, invitations, équipes, activité et jetons du compte.
- **Accès aux fichiers** et **Réglages serveur** : règles, protections et webhooks.
- **Administration de l’instance**, depuis Équipe : visible seulement pour
  l’administrateur de cette instance.

Les vues locales et publiées restent distinctes : une capture locale ne devient
pas une publication en changeant de page. Pour un dossier à accès limité,
**Équipe** conserve le parcours de revue limité aux chemins autorisés ; les
pages de projet complet et le pont Git n’y sont pas proposés.

### Reprendre une modification des droits

Une réponse perdue ne prouve pas que la modification a échoué. Si le moteur
conserve une demande de politique en attente, **Accès aux fichiers** propose
**Reprendre la modification en attente**, y compris après réouverture de
Desktop. Cette action relit la demande exacte du journal et récupère son reçu ;
elle ne transforme pas un ancien ajout en nouvelle modification des règles
actuelles. Vérifiez le dialogue puis rejouez la même demande. Le serveur reste
responsable de l’autorisation et de l’idempotence.

## Projet local

Dans un dossier existant :

```text
layrs init "Mon projet"
layrs status
layrs step
layrs diff
layrs marker create "avant-refonte"
layrs layer create "essai"
layrs layer use "essai"
```

La capture conserve les octets, les fichiers vides et les suppressions. Les dossiers `.layrs` et `.git` sont réservés et exclus. Les changements de Layer et restaurations capturent d'abord le travail courant. Une capture sans changement ne crée pas d'Operation. Les captures automatiques fonctionnent pendant l'ouverture du projet dans Desktop, après une période de calme ; elles ne constituent pas un service permanent lorsque Desktop est fermé.

Un nom que certains disques confondent avec `.git` ou `.layrs`, comme `GIT~1`, est refusé sur tous les systèmes : le fichier est à renommer. S'il est déjà enregistré, il reste lisible, mais Layrs ne l'écrit plus : renommez-le dans un dossier qui le contient, puis `layrs step`. Si aucun dossier de ce Layer ne le contient, faites-le dans un autre Layer qui l'a, puis fusionnez cet autre Layer dans le vôtre (`layrs weave autre --into main`).

La page **Changements** distingue **En cours** (différences depuis la dernière
capture, automatique ou manuelle) et **Dernière capture** lorsque rien n'attend
d'être capturé. Les fichiers d'une capture automatique restent donc consultables
après leur enregistrement, y compris après réouverture du projet. Cette lecture
ne crée aucune capture. Une capture sans observation locale est présentée comme
**Capture de référence** ; une fusion exige un choix explicite de son parent
pour afficher la comparaison. Les étapes nommées se gèrent dans **Versions**,
et la publication vers le serveur dans **Synchronisation**.

Le fichier racine `.layrsignore` ignore les fichiers non suivis : une règle par ligne, commentaires `#`, jokers `*` et `?`, composant `**`, suffixe `/` pour les dossiers, préfixe `/` pour ancrer à la racine et `!` pour réinclure. Les règles sont appliquées dans l'ordre ; la dernière correspondance prévaut. Les motifs avec `/` sont relatifs à la racine. Les classes `[...]` et les échappements `\` sont refusés explicitement. Le fichier est limité à 64 KiB UTF-8 et 512 règles ; il reste toujours capturé. Un fichier déjà suivi reste suivi même si une règle l'exclut. Une restauration qui écraserait un fichier ignoré non suivi est refusée avant écriture.

Le chemin peut être sélectionné avec `--space DOSSIER`. `--json` retourne une enveloppe structurée. Un Store d'un autre [format](decisions/0029-store-format.md) est refusé sans être modifié, avec la marche à suivre.

## Restaurer et explorer

```text
layrs restore @marker:avant-refonte --path src/main.rs
layrs undo
layrs redo
layrs timeline --limit 100
layrs restore-view operation:IDENTIFIANT
layrs history main --path src/main.rs --limit 30
layrs operation-history --search capture --since 2026-09-01T00:00:00Z --limit 30
layrs release create 1.0.0
```

Sélecteurs : ID `blake3:…`, nom exact d'un Layer (`main` ou `@layer:main` : son dernier Step dans le dossier qui le suit, même depuis une autre Room ; à défaut, celui que ce dossier connaît), `@marker:…` ou `@release:…`. Aucun choix implicite parmi des doublons ou plusieurs têtes. Une page d'historique fournit un curseur JSON réutilisable avec `--cursor` ; il reste ancré sur son Step initial pendant de nouvelles captures. Le filtre chemin suit le chemin exact et ne déduit pas les renommages.

Undo/redo et restauration de View ajoutent des Operations ; l'histoire n'est pas supprimée. Chaque `undo` répété remonte d'une étape de plus, et chaque `redo` en refait une. Les modifications non capturées du dossier deviennent d'abord un Step, que la réponse nomme ; `undo` n'enlève alors qu'elles. L'undo d'un conflit garde dans le dossier les modifications faites depuis. Après un nouveau travail, `redo OPERATION_ID` exige une cible explicite. Desktop propose les aperçus avant restauration et transformation. Si un journal de matérialisation reste ouvert après panne, `status` signale `needsRepair` et `layrs recover` vérifie les fichiers puis restaure les originaux ou finalise le résultat déjà commité. Une modification extérieure ambiguë bloque la réparation et conserve les sauvegardes.

## Rejouer, inverser et regrouper

```text
layrs replay @marker:changement --preview
layrs replay @marker:changement
layrs revert blake3:IDENTIFIANT --preview
layrs revert blake3:IDENTIFIANT
layrs squash blake3:PREMIERE_CAPTURE --preview
```

Pour un Step à plusieurs parents, replay/revert exige `--mainline STEP_PARENT`. Squash accepte une plage linéaire contiguë de la première capture jusqu'à la tête active. Les points nommés existants conservent leurs cibles. Une réécriture conflictuelle crée un descendant qui conserve les variantes. Le checkout garde sa projection précédente avec un statut conflictuel jusqu'à résolution explicite, comme pour une fusion. Un fichier que ses deux côtés changent y est fusionné ligne par ligne, comme par `weave`. Une réécriture ne laisse pas de reçu : elle n'appelle aucune Lens, et refuse de ramener un conflit de Lens, de renommage ou déjà résolu en partie : modifiez les fichiers, ou revenez en arrière avec `layrs undo`.

## Fusion et résolution

```text
layrs weave essai --into main --preview
layrs weave essai --into main
layrs weave conflicts --layer main --json
layrs resolve-term CONFLICT_ID TERM_ID --layer main --preview
layrs resolve-term CONFLICT_ID TERM_ID --layer main
layrs resolve-file CONFLICT_ID CHEMIN_DU_FICHIER_FINAL --layer main --preview
layrs resolve-file CONFLICT_ID CHEMIN_DU_FICHIER_FINAL --layer main
```

Sans `--into`, `layrs weave essai` apporte le Layer `essai` dans celui de ce dossier. Lancé dans une Room, `layrs weave` fusionne la Room dans son parent. Un conflit donne le code de sortie 3 : voir l'[ADR 0025](decisions/0025-rooms.md).

Un texte changé des deux côtés est fusionné ligne par ligne, quels que soient son nom et sa longueur : ce qu'un seul côté a changé est pris, et seules les lignes que les deux ont changées, ou qui se touchent, sont en conflit, bloc par bloc. Quand les deux côtés ont plusieurs ancêtres communs, ou un seul où le fichier est en conflit, un fichier où la fusion perdrait ce que quelqu'un a choisi est aussi en conflit, en entier : par exemple une ligne qu'une personne a remise après un retrait et que l'autre côté n'a pas, ou la version qui avait réglé un conflit et que l'autre côté a changée depuis. Plus de deux têtes sont réunies comme deux par deux, dans l'ordre de leurs identifiants : ce qui est en conflit en chemin l'est pour toutes, et ce que quelqu'un a choisi n'y est jamais perdu sans conflit. Un fichier binaire reste entier. Le résultat contient les deux ascendances et un reçu Weave atomique. Les conflits restent des objets avec leurs variantes identifiées ; choisissez le `termId` d'un élément `document.sides` du conflit affiché. La résolution crée un descendant et conserve le conflit original dans l'histoire. Une résolution partielle conserve les fichiers de la projection précédente ; la résolution complète installe les fichiers résultants. Desktop expose le même aperçu et le choix des variantes. Une Lens exécutée sans sandbox complète n'est pas acceptée.

Les aperçus de fusion et de réécriture sont sans écriture. Si le checkout contient des modifications, faites `layrs step` avant de demander l'aperçu d'une réécriture, ou celui d'une fusion dans Desktop. L'application d'un aperçu Desktop devenu périmé est refusée sans capturer de nouvel état.

Desktop peut lire le texte d'une variante (UTF-8, sans NUL, au plus 1 MiB), le copier dans un brouillon et prévisualiser un contenu final manuel. Les brouillons restent dans l'écran, séparés du conflit immuable. `resolve-file` accepte les octets exacts d'un fichier texte ou binaire, jusqu'à 188 MiB et dans les budgets globaux de résolution. Enregistrez ce fichier hors du checkout conflictuel pour garder sa projection intacte ; l'application refuse les modifications concurrentes. Un remplacement vide crée un fichier vide ; la suppression se choisit via une variante absente. `--executable` s'applique aux plateformes Unix capables de matérialiser ce mode.

Desktop embarque son worker WASM et son empreinte figée à la compilation. Lors du clonage ou de la réception d'un projet, il récupère les lenses sélectionnées et les associations de fichiers, vérifie les empreintes des modules et les met en cache pour les fusions locales. Une version révoquée connue à la prochaine synchronisation est retirée de la sélection active ; hors ligne, seule la dernière sélection vérifiée localement est connue. Le binaire worker et ses parents restent épinglés pendant l'exécution ; mémoire, durée, carburant WASM et absence d'import sont imposés. Un module altéré bloque la fusion. Les checkouts partiels conservent les variantes en conflit lorsque la sélection du projet exige une lens : leur rebase ne charge pas encore les modules du projet.

La CLI peut utiliser les Lenses WASM du projet sous Windows et Linux x86_64 en définissant `LAYRS_LENS_WORKER` (chemin absolu du binaire installé `layrs-lens-worker`, suffixe .exe sous Windows) et `LAYRS_LENS_WORKER_SHA256` (empreinte `sha256:…` issue de la distribution approuvée). Ces valeurs ne proviennent jamais du dépôt. Une configuration incomplète ou une empreinte incorrecte bloque avant capture. Sans worker configuré, aucune Lens n'est appelée : les textes sont fusionnés ligne par ligne.

## Serveur HTTPS

Installer une instance avec [le guide self-host](../deploy/selfhost/README.md). La même origine sert l'API et Studio Web. CLI et Desktop gardent leurs jetons dans le coffre du système, isolés par origine HTTPS (sous Linux, dans un fichier privé non chiffré si la session n’a pas de coffre : `layrs remote whoami` le dit) ; Studio Web les garde uniquement en mémoire.

```text
layrs remote login --endpoint https://layrs.example.com
layrs remote provision equipe mon-projet --endpoint https://layrs.example.com
layrs remote publish --endpoint https://layrs.example.com
layrs remote receive --endpoint https://layrs.example.com
layrs remote clone space:IDENTIFIANT DOSSIER_VIDE --endpoint https://layrs.example.com
layrs remote logout --endpoint https://layrs.example.com
```

`login` affiche un code à approuver sur la page HTTPS de l'instance. `LAYRS_SERVER_ENDPOINT` évite de répéter `--endpoint`. Une autorité privée peut être fournie avec `--ca certificat.pem` ; la vérification du certificat reste activée. Le dossier de clonage doit déjà exister et être vide.

Une publication dont la réponse a été perdue reste inscrite localement : relancer la publication réutilise sa transaction. `publish --integrate` conserve les têtes concurrentes, sans choisir arbitrairement un contenu. Quand les deux côtés ont avancé, un Layer a plusieurs têtes après une réception ou cette publication. Faites `receive` si ce n'est pas fait, puis `layrs weave main --into main` les réunit et `publish` envoie le résultat. Les Operations et chemins Worktree restent locaux. Layers, markers et releases sont publiés avec leurs identités natives. Les protections et droits sont vérifiés par le serveur, y compris pour les appels directs à l'API.

Desktop et Studio Web exposent les propositions de revue, versions, commentaires, approbations et demandes de modification. Les décisions se rapportent à la version exacte ; une nouvelle proposition ne récupère pas automatiquement les anciennes approbations. Le panneau CI lit les exécutions et preuves produites par le service.

## Publier et révoquer une version

Le manifeste Release et sa capture restent immuables. La publication puis la révocation créent des événements chaînés, affichés dans Desktop et Studio Web. Le rôle `release_manager` peut recevoir ces droits sans obtenir les autres droits d’écriture du projet.

```text
layrs remote releases --endpoint https://layrs.example.com
layrs remote release-events RELEASE_ID --endpoint https://layrs.example.com
layrs remote release-publish RELEASE_ID --request-id IDENTIFIANT_UNIQUE_16_CARACTERES --expected-last none --endpoint https://layrs.example.com
layrs remote release-revoke RELEASE_ID PUBLICATION_ID --request-id AUTRE_IDENTIFIANT_UNIQUE --expected-last EVENT_OBJECT_ID --reason "Version retirée" --endpoint https://layrs.example.com
```

Recopiez `lastEventObjectId` fourni par `release-events` dans `--expected-last` (`none` pour la première publication). Après une réponse perdue, rejouez exactement la même requête avec le même identifiant. Un événement concurrent exige une nouvelle lecture ; les protections et preuves CI de la capture exacte sont revérifiées au moment de publier. Une révocation n’efface ni le manifeste ni les preuves historiques.

## Vérifier l’intégrité locale

`layrs doctor --json` inspecte le store en lecture seule, même lorsque l’ouverture habituelle échoue. Desktop propose la même action dans **Diagnostic**, parmi les pages du projet. Le rapport contient les objets/lignes vérifiés, les racines de rétention et les anomalies identifiées. Aucune réparation implicite : conservez le dépôt et ses preuves avant toute intervention.

La CLI retourne 0 pour un diagnostic complet sans erreur, 1 pour une corruption, une inspection incomplète ou une erreur d’exécution. Un rapport d’intégrité valide peut donc avoir `ok: true` et `data.clean: false` : le diagnostic a fonctionné, mais le dépôt présente des erreurs. `layrs recover` reste la reprise explicite d’une écriture interrompue.

## Identité et recherche locales

```text
layrs identity --actor actor:alice --device device:portable --name Alice
layrs identity
layrs history @layer:main --actor actor:alice --since 2026-09-01T00:00:00Z --until 2026-10-01T00:00:00Z
layrs operation-history --actor actor:alice
```

L’identité est une déclaration locale explicite pour les prochaines captures manuelles/automatiques. Elle n’accorde aucun droit serveur et ne réattribue pas le passé. Desktop permet de renseigner le nom et génère des identifiants stables pour ce dépôt. Les filtres Step utilisent les observations locales, séparées du Step anonyme ; acteur et période doivent correspondre à une même observation. Sans observation correspondante, le Step ne satisfait pas le filtre.

Chaque page fige la racine et un instantané des observations : une observation ajoutée après la première page, même antidatée, n’y entre pas. Un changement de filtre exige une nouvelle recherche. Desktop regroupe visuellement les captures automatiques successives ; chaque capture reste consultable individuellement. Les observations locales ne sont pas synchronisées comme preuve d’auteur.

## Passerelle Git : commandes

Dans un projet Desktop complet, ouvrir **Import / export Git**.

1. Pour importer, choisir le dépôt Git source et, facultativement, les références
   locales complètes à prendre (une par ligne). Prévisualiser puis lire les
   branches, avertissements et volumes avant de confirmer. Les branches et tags
   sont ajoutés sans remplacer les fichiers courants ; utiliser **Layers** pour
   travailler sur une branche importée.
2. Pour exporter, choisir un **nouveau dossier hors du projet Layrs** et le mode :
   historique, références précises ou capture seule. L’aperçu vérifie la
   destination et fige l’état natif ; la compatibilité des objets/références est
   vérifiée pendant l’export. Le résultat est un dépôt Git **bare**, sans dossier
   de travail, avec un rapport de références et d’avertissements.
3. Refaire l’aperçu si le projet ou la source ont changé. Les aperçus expirent et
   ne sont pas réutilisables après confirmation. Un export interrompu conserve
   sa destination pour diagnostic ; la reprise exacte se fait par la CLI avec
   `--resume`. Ne pas effacer ce dossier pour masquer une erreur.

Un Git installé est nécessaire. Les chemins réservés, LFS, submodules et
historiques non représentables sont refusés selon la matrice du pont. Le rapport
est consultable sur la page après réussite ; les limitations existantes du
moteur ne sont pas transformées en capacités par l’assistant.

Les commandes CLI correspondantes restent disponibles :

```text
layrs git import CHEMIN_GIT --dry-run
layrs git import CHEMIN_GIT
layrs git export NOUVEAU_DEPOT_BARE
layrs git export NOUVEAU_DEPOT_BARE --snapshot blake3:IDENTIFIANT
layrs git export DEPOT_INTERROMPU --resume
```

L'import conserve une provenance explicite et ne remplace pas le checkout courant. L'export exige une nouvelle destination ; ses objets sont vérifiés avec `git fsck`. Les captures conflictuelles et signatures non transférables sont signalées explicitement. Voir [la matrice de correspondance](../crates/layrs-git-bridge/README.md).

La progression est écrite sur stderr ; stdout conserve l'enveloppe JSON. `--resume` exige la destination et le plan exacts de l'export interrompu ; il ne transforme pas un dépôt arbitraire en destination autorisée. Les filtres `operation-history --actor ACTOR_ID --since RFC3339 --until RFC3339` portent sur les Operations locales. Les bornes temporelles sont inclusives et comparent les instants, indépendamment du fuseau ; les Steps anonymes ne reçoivent pas de date artificielle.

Le scan/export Git dispose de 60 secondes par défaut, réglables par `--timeout-seconds N` (1 à 86 400). L’export de 2 000 commits a été mesuré à 15,246 secondes après passage au format pack Git. Cette mesure synthétique ne garantit pas un délai pour tout dépôt. L'installation atomique native après le scan possède ses propres limites d'admission et n'est pas couverte par ce délai Git.

## Limites encore ouvertes

La liste complète est dans le [travail ouvert](plans/open-work.md).

- Changements fichier/dossier et symlinks Linux matérialisés avec sauvegarde et reprise, y compris après interruption. Modifications de symlinks refusées sous Windows/macOS ; bit exécutable non matérialisable sous Windows.
- Capture et restauration en flux bornées à 4 000 000 d'entrées, dossiers compris ; seul le disque borne la taille des fichiers. Un checkout partiel garde ses [propres bornes](contracts/partial-projections.md#local-operations). Les parcours locaux de 1 GiB sont qualifiés Windows/Linux ; les parcours HTTPS complets de 100 MiB et 1 GiB sont qualifiés sous Windows, avec modification incrémentale et restauration exactes. Le [guide de tests](development/testing.md#large-files-over-https) décrit la recette ; les temps observés ne garantissent pas ceux d'une installation en production.
- Le serveur borne ce qu'il vérifie pour une publication : 64 MiB par objet, 256 MiB de métadonnées, et 4 GiB de contenu relu pour des fichiers qui répètent les mêmes chunks plus de 64 fois. Dépasser entraîne un refus explicite. Ce ne sont pas des quotas de disque.
- Les gros diffs affichent chemins, identités, tailles et modes sans charger tout le texte ; le rendu détaillé est conservé tant que les fichiers changés totalisent au plus 8 MiB, quelle que soit la taille du projet. Les API historiques retournant tous les octets et la résolution sémantique gardent leurs propres limites de 64/256 MiB.
- Lens WASM isolée et reçus testés sous Windows et Linux x86_64 ; distribution signée, recette macOS et pilote PME externe restent à effectuer.
- Les accès limités gardent leurs composants et commandes spécifiques ; les vues complètes Web/Desktop partagent les composants de collaboration et d’administration. Le pilote Compose HTTPS local est documenté dans `deploy/selfhost/LOCAL-PILOT.md`. La recette visuelle Web reste distincte de la recette Desktop native.

## Prévisualiser une restauration et rétablir un marker

`layrs restore @marker:baseline --path fichier.txt --preview --json` décrit les
changements et collisions sans capturer le travail présent. Pour appliquer ce
plan, passez l'objet `data.preview.expected` comme JSON à `--expected` avec la
même cible et le même chemin. Un changement d'Operation, de contenu ou de portée
impose une nouvelle prévisualisation. `restore-view OPERATION_ID` accepte les mêmes
options. Desktop transmet ce contrôle automatiquement après son aperçu.

`layrs marker show MARKER_ID` rétablit la visibilité de l'objet immuable masqué,
sans déplacer les Layers ni capturer les fichiers présents. Desktop propose
« Rétablir un repère masqué » avec son identifiant exact, que `layrs markers`
affiche tant qu'il est visible. Les noms de markers
peuvent être ambigus : dans ce cas, utilisez l'identifiant. Une Release corrigée
utilise un nouvel objet et un nouveau numéro de version ; la révocation conserve
l'ancien manifeste.

## Sélection Git

```text
layrs git import DEPOT_GIT --ref refs/heads/main --ref refs/tags/v1.0 --dry-run
layrs git import DEPOT_GIT --ref refs/heads/main --ref refs/tags/v1.0
layrs git export DESTINATION_NEUVE --ref refs/heads/main
```

Les références doivent être complètes et exactes. Chaque sélection conserve tous
les ancêtres nécessaires, y compris les parents de fusion. Les noms d'export
correspondent aux Layers et points natifs ; un Layer à plusieurs têtes exige de
choisir sa référence de tête explicite. La reprise d'export exige le même ensemble
de références, quel que soit leur ordre. `--snapshot` est incompatible avec `--ref`.
L'import rejoué valide sa provenance et son reçu natif. Pour conserver une
acquisition complète avant conversion, créer un cache hors du dépôt source :

```text
layrs git scan-cache DEPOT_GIT --output CACHE --ref refs/heads/main --json
layrs git import-cache CACHE --digest sha256:DIGEST --dry-run --json
layrs git import-cache CACHE --digest sha256:DIGEST --json
```

Conserver séparément le digest complet renvoyé par la première commande. La
reprise vérifie le cache et reconstruit le plan sans source ni processus Git.
Elle recommence la conversion depuis le premier commit du cache ; une acquisition
interrompue avant sa publication doit être recommencée. Le cache contient les
octets sensibles de l'histoire sélectionnée : protéger son emplacement et son
digest, sans le ranger dans les métadonnées `.layrs`. Les modifications de source
postérieures au cache ne sont pas incluses. Détails et bornes :
[pont Git](../crates/layrs-git-bridge/README.md).

## Revue, preuves et invitations depuis la CLI

L'historique publié est consultable avec `layrs remote history STEP_ID --endpoint
https://layrs.example.com`, puis `layrs remote history STEP_ID CURSOR --endpoint
https://layrs.example.com` pour la valeur `next` reçue. La page contient les captures
et leurs parents, ancrés sur le même Step immuable même si une Layer avance.
Desktop propose **Contenu publié → Historique**, le Web **Historique**, avec une comparaison avec chaque
parent. Les droits sont revérifiés à chaque page ; après changement de droits,
recommencer le parcours. Les observations locales (date, acteur et motif de
capture automatique) ne sont pas inventées sur le serveur. Les filtres locaux
par chemin/acteur restent dans **Historique** local du Desktop.

Bornes du parcours distant : 1 à 100 captures par page (30 dans la CLI/UI),
100 000 objets visités, 64 Mio de métadonnées lues et 2 Mio de captures retournées.
Une capture inaccessible ou corrompue fait échouer la page entière ; aucun trou
silencieux n'est présenté comme un historique complet.

```text
layrs remote reviews --endpoint https://layrs.example.com
layrs remote review REVIEW_ID --endpoint https://layrs.example.com
layrs remote review-action REVIEW_ID commentaire.json --endpoint https://layrs.example.com
layrs remote runs --endpoint https://layrs.example.com
layrs remote run RUN_ID --endpoint https://layrs.example.com
layrs remote run-cancel RUN_ID annulation.json --endpoint https://layrs.example.com
layrs remote invitations-inbox --endpoint https://layrs.example.com
layrs remote invite-member invitation.json --endpoint https://layrs.example.com
layrs remote invitation-decision INVITATION_ID accept --endpoint https://layrs.example.com
layrs remote storage-budget --endpoint https://layrs.example.com
```

`reviews` et `runs` renvoient `nextCursor` : passez-le comme argument pour continuer.
Un changement de droits exige de recommencer la lecture. Les fichiers de requête
JSON sont limités à 256 Kio ; ils contiennent les données métier, jamais le token
de session. Exemple de commentaire :

```json
{"idempotencyKey":"commentaire-unique-0001","version":1,"action":"comment","body":"À vérifier","anchor":null,"replyTo":null}
```

Pour annuler une exécution : `{"idempotencyKey":"annulation-unique-0001","reason":"Remplacée par une nouvelle capture"}`.
L'annulation bloque toute preuve ultérieure et conserve une trace immuable. Elle
ne termine pas un conteneur externe à distance ; le délai du runner reste applicable.

Le runner enregistre d'abord sa préparation (`POST /runs/pending`) : l'écran
indique **En attente de démarrage** pendant le téléchargement et la vérification
du Step exact. Après matérialisation, son signal `POST /runs/RUN_ID/begin` fait
passer l'état à **En cours**. Le serveur refuse une preuve avant ce signal et
refuse le démarrage après annulation, expiration ou changement des autorisations.
Le signal est une déclaration de l'exécuteur, pas une surveillance de son processus.
Les intégrations utilisant l'ancien `POST /runs` déclarent toujours directement
leur exécution en cours. Aucun ordonnanceur hébergé n'est fourni.

Une invitation indique `recipientPrincipalId`, `role` (`member` ou `auditor`),
`expiresInSeconds` et `idempotencyKey`. Le destinataire doit déjà disposer d'un
compte sur l'instance et accepter explicitement. Aucun email n'est envoyé.
Voir [le contrat des invitations](../deploy/selfhost/INVITATIONS.md).

Les **Équipes du projet** regroupent des comptes humains déjà actifs dans
l'organisation. Chaque équipe accorde un rôle (`member`, `auditor` ou
`release_manager`) dans le projet courant. Retirer un membre ou archiver une
équipe retire ses droits propres ; les accès individuels et ceux d'autres équipes
restent indépendants, et une interdiction explicite reste prioritaire. La gestion
requiert l'administration du projet. Le serveur conserve chaque version pour audit.

```text
layrs remote teams --endpoint https://layrs.example.com
layrs remote team-members --endpoint https://layrs.example.com
layrs remote team-create equipe.json --endpoint https://layrs.example.com
layrs remote team-update TEAM_ID equipe.json --endpoint https://layrs.example.com
layrs remote team-history TEAM_ID --endpoint https://layrs.example.com
layrs remote team-archive TEAM_ID archivage.json --endpoint https://layrs.example.com
```

Création : `{"idempotencyKey":"equipe-design-0001","expectedVersion":0,"name":"Design","role":"member","memberPrincipalIds":["PRINCIPAL_ID"]}`.
Pour modifier, utilisez la version courante dans `expectedVersion` et une nouvelle
clé. Rejouez exactement le même fichier et la même clé si la réponse est perdue.
Une version périmée est refusée : relisez l'équipe avant de décider du changement.
L'archivage exige `idempotencyKey`, `expectedVersion` et `reason`. La pagination
d'historique reprend avec `team-history TEAM_ID NEXT_AFTER ANCHOR_VERSION`.
Bornes actuelles : 32 équipes conservées (archives comprises), 64 membres par équipe et budget partagé des
32 entrées de politiques. La création d'un compte ou son admission dans
l'organisation reste une action distincte.

Pour choisir explicitement les têtes distantes, l'administrateur prépare un
fichier `choix.json` : `{"layer":"LAYER_ID","chosenHeads":["STEP_ID"],"reason":"Motif de la décision"}`.
Un tableau vide retire toutes les têtes du Layer sans supprimer ses anciennes
captures. Les protections et preuves exigées restent appliquées aux têtes choisies.

```text
layrs --json remote choose-preview choix.json --output apercu.json --endpoint https://layrs.example.com
layrs remote choose-apply apercu.json --endpoint https://layrs.example.com
```

L'aperçu liste têtes actuelles, nouvelles têtes et têtes écartées, et capture la
View/génération attendues. `--output` crée un fichier UTF-8 neuf, sans écraser
d'aperçu existant. Après une réponse perdue, rejouez **le même aperçu**. Une vue
périmée exige un nouvel aperçu explicite. Desktop expose ce parcours dans
**Synchronisation → Captures candidates et têtes publiées**. Seuls les administrateurs de
l'organisation possédant aussi `policy.administer` peuvent appliquer ce choix.
Il ne modifie pas le checkout local ; utilisez ensuite `remote receive`.

Les brouillons Web/Desktop restent sur l'appareil, isolés par serveur, compte,
projet, revue et version. Leur restauration est explicite ; aucun envoi automatique.
Une notification ouvre la version concernée, en lecture seule si elle est ancienne.
Une correction de commentaire crée une révision auditée et conserve le texte initial,
son auteur, sa version et son ancrage. Seul l'auteur encore autorisé peut la publier :

```text
layrs remote review-correct REVIEW_ID COMMENT_ID correction.json --endpoint https://layrs.example.com
layrs remote metrics --endpoint https://layrs.example.com
```

Exemple de correction : `{"idempotencyKey":"correction-unique-0001","version":1,"expectedRevision":0,"body":"Texte précisé","reason":"Correction d'une imprécision"}`.
`expectedRevision` vaut zéro pour le texte original, puis la dernière révision lue.
Une révision concurrente impose de recharger ; rejouer exactement la même requête
retrouve la même trace. Les métriques sont réservées à l'administrateur de l'instance.

## Lire et comparer les variantes d'un conflit

```text
layrs weave conflicts
layrs conflict-variant CONFLICT_ID TERM_ID --layer main
layrs conflict-variant CONFLICT_ID TERM_ID --layer main --output ../version
layrs conflict-variant CONFLICT_ID TERM_ID --layer main --against BASE_OR_OTHER_TERM_ID
layrs conflict-variant CONFLICT_ID --layer main --output ../fusion.txt
# corrigez ../fusion.txt, puis :
layrs resolve-file CONFLICT_ID ../fusion.txt --layer main
```

Dans un texte, seules les lignes changées des deux côtés sont en conflit, par
blocs ; le reste est déjà fusionné. `weave conflicts` donne l'ID de chaque bloc, dans
l'ordre du texte. Sans `TERM_ID`, `conflict-variant` donne ce texte fusionné, avec
les deux versions de chaque bloc ouvert, entre des marqueurs qui portent le nom de
leur Layer, ou l'ID de leur Step si elle n'est pas connue. Celle de ce dossier est
la première, quand l'histoire la reconnaît. Enregistrez ce texte hors de ce dossier,
corrigez-le, puis rendez-le avec `resolve-file`. Un conflit sur tout le fichier n'a
pas de bloc : donnez le `TERM_ID` de la version à écrire. Le fichier garde son mode
exécutable ; `--executable` ou `--not-executable` le choisit, ce qu'il faut faire
quand les versions ne s'accordent pas dessus. `resolve-block` garde une version d'un
seul bloc ; `resolve-term` remplace tout le fichier par une version. Avec un
`TERM_ID`, `conflict-variant --output` écrit cette version telle quelle dans un
nouveau fichier : une image, ou un texte trop long pour l'écran.

La comparaison est en lecture seule, avec IDs et diff textuel borné. Les contenus
binaires, structurels ou dépassant les limites restent identifiés explicitement.
Le Desktop propose la même comparaison entre bases et variantes avant le choix.
Une résolution n'est enregistrée qu'à l'application de son aperçu.

Les conflits natifs sont des Steps immuables. `resolve-term` ou `resolve-file`
enregistrent la résolution ; la dernière résolution installe les fichiers.
`continue` n'est pas nécessaire. Pour revenir à une View antérieure, utiliser
`restore-view OPERATION --preview`, puis l'application protégée, ou `undo`.
Ces actions ajoutent de l'histoire et conservent le Step conflictuel.

Un conflit de renommage peut concerner plusieurs chemins. `resolve-term` choisit
alors une variante complète pour tous ces chemins ; Desktop présente leur liste
et le même aperçu. La comparaison d'un fichier seul et `resolve-file` refusent ce
cas, car ils ne décriraient pas la création/suppression des autres chemins.
Un tel conflit qu'une version plus ancienne de Layrs a enregistré peut ne plus se
lire : `layrs undo`, puis refaites la fusion.

## Historique distant et transformations publiées

```text
layrs remote history STEP_ID --path docs/readme.txt --endpoint https://layrs.example.com
layrs remote history STEP_ID --actor actor:IDENTIFIANT --since 2026-09-01T00:00:00Z --endpoint https://layrs.example.com
layrs remote publish-candidates --endpoint https://layrs.example.com
layrs remote choose-preview choix.json --output apercu.json --endpoint https://layrs.example.com
layrs remote choose-apply apercu.json --endpoint https://layrs.example.com
```

Le filtre distant accepte un chemin exact de 256 octets UTF-8 maximum. Réutiliser
le curseur exige le même chemin. Il compare chaque capture à ses parents et ne
déduit pas une continuité de renommage. L'interface Desktop/Web propose ce filtre.

`--actor`, `--since` et `--until` filtrent la première réception authentifiée sur le
serveur, avec bornes de date inclusives. L'acteur ayant publié et la date de
réception sont affichés séparément du Step : ils n'attribuent pas la création de
son contenu. Les captures admises avant cette fonctionnalité restent sans cette
métadonnée. Le curseur conserve les filtres et le snapshot des observations ; un
ancien curseur v1 exige de recommencer la recherche.

Après un regroupement de captures déjà publiées, capturez le travail courant avec
`layrs step`. `publish-candidates` admet sa fermeture immuable sans déplacer les têtes ni les
points nommés distants. Le choix administratif est une seconde action explicite,
avec aperçu et protections habituelles. Un ancien clone conserve ses têtes
concurrentes après réception ; aucun effacement de son histoire n'est implicite.
Une publication refusée produit une erreur CLI/Desktop ; elle n'est pas annoncée
comme réussie. Après une réponse perdue, rejouer la même action retrouve son reçu.

Desktop permet d'annuler clones, réceptions et publications ; la CLI utilise
Ctrl+C pour demander la même annulation. Réception et publication exigent un
checkout propre, sans capture automatique implicite. L'annulation attend la
réponse de la requête en cours (timeout 30 s) ;
si l'application a déjà commencé, l'interface l'indique et attend son résultat.
Après annulation confirmée, les fichiers et l'historique local sont conservés.
Une publication annulée avant sa transaction ne déplace pas les têtes distantes ;
des objets transférés peuvent rester orphelins. Dès qu'une transaction est
journalisée ou a pu être envoyée, l'annulation n'est plus confirmable : attendez
le reçu ou rejouez la publication exacte après une réponse perdue. Fermer
brutalement le processus n'est pas une confirmation d'annulation.
