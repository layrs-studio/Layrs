# 0025 — Rooms : espaces de travail légers

Date : 4 novembre 2026, révisé le 30 décembre 2026. Statut : accepté. Remplace le
terme « Worktree » dans le produit.

## Nom

**Room** est le nom produit d'un espace de travail sur une Layer. `loom` est un
alias facultatif de la commande, `worktree` reste accepté pour compatibilité. Le
code interne garde `Worktree` ; les clés JSON existantes (`worktree`,
`worktreeId`…) ne changent pas : ce sont des interfaces machine.

## Comportement retenu

Une Room doit être assez légère pour qu'on en ouvre une sans y penser, en
particulier une par agent :

- **Créer ou supprimer une Room est quasi instantané** et ne copie pas le projet.
- **Une Room a sa propre Layer**, dérivée de celle du dossier où elle est créée,
  à sa Step courante (ses modifications sont capturées d'abord). Ce dossier est
  son **parent** : le projet, ou une autre Room. Ses changements restent sur sa
  Layer (Steps) jusqu'à leur **Weave** vers celle du parent.
- **Une Room se présente comme un dossier complet** : l'agent lit, écrit, compile
  et teste normalement. Les outils ne voient jamais un dossier partiel.
- **Par défaut une Room est physique** : un dossier réel complet, lu comme n'importe quel dossier.
  `--virtual` crée une Room virtuelle (VFS) : ses fichiers apparaissent à la
  lecture, remplis depuis le Store. Chaque ouverture d'un placeholder in-sync
  coûte ~0,04 ms de plus qu'un fichier ordinaire (~0,4 s par lecture de
  10 000 fichiers, à chaque lecture), ce que la règle « plus rapide que git
  sur chaque commande » ne permet pas par défaut. Sur une plateforme sans VFS
  qualifié, `--virtual` donne une Room physique et la commande le dit. Les
  Rooms existantes gardent leur type.
- **Emplacement par défaut hors de l'arbre du projet** : sous Windows
  `%LOCALAPPDATA%\Layrs\rooms\<Space>\<Room>` (hors OneDrive, chemin court, pas
  d'imbrication de racines de synchronisation) ; Linux
  `$XDG_DATA_HOME/layrs/rooms/…`.
  Le registre des Rooms vit dans `.layrs/rooms/`. Les outils qui parcourent le
  projet principal ne voient donc jamais les Rooms.
- **Commandes** : `layrs room new NOM [--virtual]` (affiche le chemin), `room list`,
  `room path NOM`, `room drop NOM [--force] [--full] [--discard-ignored]`, et
  `layrs weave [ROOM] [--into LAYER] [--preview] [--capture]`, la seule commande
  de fusion (`layrs merge` et `layrs room merge` en sont d'autres noms).

- **Une Room ne change jamais de Layer** : on en ouvre une autre. `layrs layer use`
  y refuse toute Layer que la sienne, dans Desktop aussi. Aucun autre dossier ne
  va sur la Layer d'une Room ouverte. Une Room qu'une version plus ancienne a
  laissée sur une autre Layer revient par `layrs layer use room/NOM`, et
  `layrs merge` y apporte ensuite le travail fait là-bas. Sans son dossier,
  `room drop --force` donne son dernier Step, et sa Layer garde le reste.

## Fusionner entre dossiers

- **Où va le travail.** Sans nom, `weave` prend la Room où il est lancé. Une Room
  va chez son parent, depuis son dossier ou celui du parent ; d'ailleurs, la
  commande refuse et demande `--into`. Dans une Room, le nom de son parent, ou
  celui d'une Layer comme `main`, apporte ce travail **ici**. Un nom porté à la
  fois par une Room et par une Layer est refusé.
- **Où la fusion s'écrit** : dans le dossier qui suit la Layer cible, dont les
  fichiers sont mis à jour ; à défaut dans le projet, où seule la Layer avance.
  Une Room virtuelle ne reçoit pas encore de fusion.
- **Un conflit s'enregistre dans le dossier où la commande est lancée, jamais dans
  un autre.** D'une Room vers son parent, rien n'est écrit : on apporte d'abord
  le travail du parent dans la Room, on y résout, puis on fusionne à nouveau.
- **Deux Rooms qui ont chacune ramené `main` ne sont pas en conflit pour autant** :
  la fusion part de tout ce qu'elles ont en commun, comme `git`
  ([ADR 0010](0010-weaves-and-lens-reconciliation.md)).
- **Code de sortie 3** pour un conflit, enregistré ou seulement prévu, d'une
  fusion, d'un `replay` ou d'un `revert`. Rien à fusionner : une phrase et 0.
- **Un conflit à résoudre arrête les fusions suivantes** vers la même Layer, la
  même fusion redemandée comprise, qu'un dossier suive cette Layer ou non : elle
  n'est faite qu'une fois résolue. Une Room arrêtée sur un conflit n'est pas
  fusionnée non plus (code 3). Une Layer sans dossier l'est, avec ses conflits.
- **Ce qui est fusionné.** `room drop` laisse partir une Room sans `--force` quand
  la Layer de son parent tient son dernier Step, ou quand la Room a été
  fusionnée ailleurs et que ce travail y est encore.
- **Supprimer un parent.** `room drop` refuse une Room dont d'autres sont issues.
  Avec `--force`, elles passent au parent du dessus. Celles qui tiennent du
  travail que ce parent n'a pas le gardent : le `drop` le dit, puis la fusion
  qui l'apporte. Une Room, issue d'elle ou non, qui n'était fusionnée que dans la
  Room supprimée est à fusionner de nouveau.

## Invariants

- Les garanties de la ADR 0024 et des contrats de matérialisation restent
  entières : aucun octet servi ou admis sans correspondre à son identifiant de
  contenu ; aucune écriture utilisateur perdue ou déplacée sans preuve.
- Durabilité « comme git » pour les fichiers projetés depuis le Store : un fichier abîmé par une coupure apparaît comme une
  modification et se restaure depuis l'historique.
- Avance rapide sous le contrat de git (`materialize::direct`) : ni journal ni fsync ; un arrêt brutal peut laisser
  le dossier en partie à jour, `status` le montre, rien n'est perdu dans le
  Store. Chaque chemin touché a été prouvé égal à sa base avant (vérification
  préalable) ; un original est déplacé de côté puis prouvé de nouveau là, sous
  scellé (identité, longueur, date) ; un original changé entre-temps revient
  à sa place et l'opération refuse ; un refus avant toute installation remet
  chaque original à sa place et nomme ceux qu'il n'a pas pu remettre.
  L'écriture suivante remet d'abord en place chaque original que la tentative
  arrêtée avait déplacé et que rien n'a remplacé. La même avance rapide
  relancée termine alors le travail : un chemin déjà à son état final ne
  l'arrête pas ; tout autre contenu est refusé et nommé, comme un fichier suivi
  que l'utilisateur a supprimé. Du dossier de la tentative arrêtée s'effacent
  ensuite les originaux que le Store possède, contenu et mode ; tout autre
  fichier y reste.
- `room drop` refuse une Room dont des changements ne sont ni capturés ni
  fusionnés, sauf `--force` qui capture d'abord : rien de ce que la capture
  voit n'est effacé sans avoir été conservé dans le Store. La réponse donne le
  dernier Step : le Layer cible de la fusion y mène, ou celui de la Room si
  rien n'a été fusionné. Si la Room n'est plus dans son dossier (supprimé,
  déplacé ou remplacé à la main), `--force` la ferme sur son dernier Step
  capturé et laisse ce qui se trouve à cet endroit. Une réécriture qui garde
  exactement taille et dates n'est vue, comme dans git, que par
  `room drop --full` (voir « Garde-fous » et « Limites assumées »).
  `--full` ne change que la vérification du contenu capturé : il ne lève
  pas le filtrage de `.layrsignore`. Or le `drop` efface tout le dossier :
  un fichier ou un dossier non vide que la capture tient à l'écart (ignoré,
  ou `.git`) refuse le `drop`, `--force` compris, et la commande le nomme.
  `--discard-ignored` l'efface avec le dossier ; sinon on le sort de la
  Room d'abord. Un chemin déjà suivi puis ignoré reste capturé et ne
  bloque pas. Une Room virtuelle applique la même règle : son hôte VFS
  nomme ce que sa capture vérifiante a tenu à l'écart, pendant son propre
  parcours des métadonnées (aucun fichier ouvert ni hydraté, seule l'entrée
  de contrôle `.layrs` validée est exemptée) ; un hôte plus ancien qui ne le
  dit pas est arrêté puis remplacé, et sans réponse le `drop` refuse.
- `weave` fusionne la dernière Step capturée de la Room, lue dans
  l'Opération active de son Worktree, sans lire ses fichiers : une
  modification de la Room qui n'a pas été capturée reste dans la Room et la
  sortie le rappelle ; `--capture` capture d'abord la Room. `room drop`
  continue de protéger ce qui n'est ni capturé ni fusionné. Quand la cible
  contient déjà la Step de la Room, `weave` n'a rien à fusionner mais
  enregistre cette fusion si la Room l'ignorait (fusion interrompue avant
  d'être notée) ; `--preview` n'écrit rien.
- `weave` ne capture le dossier qui reçoit la fusion que pour y enregistrer un
  conflit, qui se résout et s'annule sur un dossier capturé. Sinon une modification de travail sur un
  chemin que la fusion n'écrit pas est conservée telle quelle, sans être
  enregistrée ; un chemin que la fusion écrit doit encore avoir son contenu de
  base, prouvé juste avant son remplacement, sinon la fusion refuse avant
  toute écriture (de même pour un dossier remplacé par un fichier qui contient
  autre chose que du contenu suivi supprimé par la fusion). `--preview`
  n'exige pas un dossier propre.
- Le statut et la capture d'une Room virtuelle sont en O(changements) : un
  fichier jamais modifié reste identique à sa base sans être relu.

## Détection des changements

Une Room reconnaît un fichier inchangé **sans le relire**, avec un contrat
« comme git ». La preuve dépend du type d'entrée :

- **Placeholder virtuel** : l'état *in-sync* de CFAPI (politique `TRACK_ALL` :
  toute écriture de données ou de métadonnées l'efface), lu dans l'énumération
  du répertoire (tag de reparse, sans ouvrir le fichier), plus la taille du
  catalogue et le numéro de fichier NTFS du placeholder créé pour ce chemin. Le
  contenu est alors celui de la base, que le fichier soit hydraté ou non : un
  `grep` sur toute la Room ne rend pas le `step` suivant coûteux.
- **Fichier ordinaire ou placeholder modifié** : l'**index de Room** (un par
  Worktree, dans les métadonnées du Store). Chaque entrée associe un chemin à
  son FileId, sa taille, son bit exécutable, sa clé stat (taille, date de
  modification, date de création ; inode et ctime sous Unix) et l'instant où
  ce contenu a été prouvé. Le fichier est inchangé si la clé stat énumérée est
  identique et si sa date de modification précède cet instant d'au moins une
  marge. Sinon il est « racy » comme dans git et il est relu. La marge vaut
  100 ms sur NTFS/ReFS et 2 s ailleurs. Elle doit dépasser la finesse des dates
  du volume plus un battement d'horloge du noyau (10 ms au plus), dont une
  date peut retarder. ext4, btrfs, xfs et tmpfs datent à la nanoseconde, mais
  ext4 date à la seconde quand ses inodes font 128 octets (ext3, petits
  volumes) : 1 s n'y suffit pas, et rien ne le distingue par son nom.
- **Tout le reste** est relu et haché comme aujourd'hui.

L'index est un cache :

- il est rangé, avec le cache de projections, dans une base SQLite de caches
  dérivés (`metadata/derived.sqlite3`). Une commande relit ce que la
  précédente vient d'écrire, et sur une machine dont l'antivirus analyse en
  temps réel, ouvrir un fichier de données fraîchement écrit coûte ~5 ms de
  plus qu'une page de cette base. Contrat de cette
  base :
  - chaque valeur garde son encodage, sa liaison et sa somme de contrôle ; la
    base n'est qu'un conteneur. Elle y est rangée compressée (une trame zstd
    qui déclare sa taille, bornée avant d'être décompressée ; version 2 de la
    base) : un index de changements ou une projection tient en environ un
    tiers ;
  - écritures sans synchronisation, journal en mémoire : ce cache ne crée
    jamais d'autre fichier que la base. Toute connexion passe par un VFS qui
    n'ouvre que le fichier de base : un journal, un `-wal`
    ou un `-shm` posé à côté (planté, ou d'un autre programme) n'est jamais
    vu, rejoué, ouvert ni supprimé. Les lecteurs ouvrent en lecture seule une
    base en mode retour arrière, vérifient le schéma puis lisent dans une
    même transaction ;
  - un écrivain n'écrit jamais dans un fichier de base à plusieurs liens : le
    VFS refuse toute ouverture en écriture d'un fichier lié ailleurs ou point
    de réanalyse, vérifié sur le handle que SQLite a ouvert (Windows), et
    l'écrivain reprend le nom (le retire puis crée une base neuve) à un
    fichier lié ailleurs (sauvegarde par liens physiques, ou lien planté),
    étranger ou abîmé ; une base vide est initialisée sur place ; une base
    occupée, ou d'une version plus récente de ce cache, est un défaut de
    cache et reste en place ;
  - tout accès vérifie le schéma exact (marqueur et version d'abord, puis au
    plus les quatre objets attendus, de longueur bornée) puis n'exécute que
    des requêtes fixes (`trusted_schema=OFF`, mode défensif) ; une valeur est
    lue par la requête qui vérifie son type et sa taille ;
  - une base ou une valeur abîmée (lue par un lecteur ou un écrivain) est lue
    vide et remplacée à la prochaine écriture ; un index illisible parce que
    la base est occupée ou plus récente est lu vide et n'est jamais réécrit
    par-dessus ;
  - la base du Store suit la même règle : ses écrivains
    passent par le même VFS, qui n'ouvre que la base et son `-wal` (chacun à
    un seul lien), ne voit jamais de journal de retour arrière, et prennent
    `locking_mode=EXCLUSIVE` avant leur première lecture (index du WAL en
    mémoire, aucun `-shm`) ; ses lecteurs l'ouvrent `immutable=1` et ne
    regardent aucun fichier annexe. Ils ouvrent toujours avec
    `SQLITE_OPEN_NOFOLLOW` (SQLite refuse un chemin dont la résolution suit
    un lien), et le VFS refuse un nom qui est un lien *avant* que SQLite ne
    l'ouvre (sous Unix, SQLite change le mode d'un `-wal` vide qu'il ouvre ;
    sous Windows, il crée la cible absente d'un `-wal` lié). Une base ou un `-wal` vide qui partage son fichier avec un autre
    lien (sauvegarde par liens physiques, `cp -al`) reçoit d'abord un
    fichier à lui : la base est copiée, synchronisée et renommée sur son nom,
    le nom du `-wal` vide est retiré, un `-wal` qui contient des trames est
    copié lui aussi ; l'autre lien garde ses octets, comme avec git. Risques
    acceptés : un nom remplacé entre le contrôle et l'ouverture reste
    possible (sous Unix, SQLite ne donne pas son descripteur et le nom est
    revérifié après ; sous Windows, un lien symbolique planté là pour un
    `-wal` absent fait créer sa cible, vide, avant le refus : il faut le
    privilège des liens symboliques ; la copie d'un `-wal` à trames puis de
    la base n'est cohérente que si personne n'écrit par l'autre lien
    pendant ce temps : un tel `-wal` n'existe qu'après un arrêt brutal ou
    pendant qu'un écrivain le tient, et deux Stores liés en écriture en même
    temps ne sont pas une configuration prise en charge).
    Ces garanties couvrent
    `layrs.sqlite3` et `derived.sqlite3`, pas encore les autres bases ni le
    fichier de verrou. Un `-wal` planté *avec des trames valides*
    est replié dans la base par le prochain écrivain, comme le ferait
    SQLite : un processus qui peut écrire dans `metadata/` peut aussi
    remplacer la base elle-même, ce n'est donc pas une élévation. La base
    candidate d'un compactage (`VACUUM INTO`, maintenance) reste hors de ce
    VFS ;
- s'il est illisible, tout est relu ;
- il n'est écrit qu'après acceptation de la capture ;
- une entrée ne naît que d'un contenu prouvé : soit haché par la capture, soit
  écrit par la matérialisation pendant qu'elle tient le fichier en écriture
  exclusive. Une création à neuf (Room physique) tient chaque fichier écrit
  jusqu'à ce que la marge de dates du volume soit passée, puis compare
  l'énumération aux métadonnées prises par le handle d'écriture : la preuve,
  datée de ce moment, n'est pas « racy ». Sous Unix, où aucun
  handle n'exclut les autres écrivains, elle donne à chaque fichier une date de
  modification antérieure de deux marges au début de l'écriture, prend ses
  métadonnées, puis relit et hache le fichier : toute écriture ultérieure porte
  une autre date, et la preuve n'est pas « racy » non plus.

Limites assumées, comme git :

- un programme qui garde un fichier ouvert après l'avoir écrit, car NTFS ne met
  à jour l'entrée de répertoire qu'à la fermeture : `room step` exige déjà que
  les écrivains soient arrêtés ;
- un outil qui réécrit un fichier en conservant exactement sa taille et ses
  dates ;
- les liens physiques vers des fichiers ordinaires.

Garde-fous :

- `room drop` capture d'abord tout ce qu'il voit, avec les passes de la
  vérification complète (une passe qui retrouve exactement la base suffit,
  sinon deux passes égales). Une
  Room physique fait confiance à son index de changements comme git à son
  index : une entrée prouvée dont les métadonnées
  sont identiques et qui n'est pas « racy » n'est pas relue ; les autres le
  sont. Une réécriture qui garde exactement taille et dates n'est donc vue,
  comme dans git, que par `room drop --full`, qui relit et hache tout le
  contenu local sans confiance dans l'index. Une Room virtuelle hache chaque
  placeholder modifié ;
- chaque placeholder énuméré in-sync est réinspecté en direct par un handle
  d'attributs : état in-sync natif, octets modifiés nuls, identité et numéro
  de fichier. Ce handle n'accède pas aux données, donc rien n'est hydraté ni
  scanné. Un écrivain resté ouvert, invisible à l'énumération, est ainsi
  détecté ;
- s'il reste un changement, il est capturé et le `drop` refusé (sauf
  `--force`, qui le conserve sur la Layer de la Room) ;
- tout écrasement par une matérialisation revérifie le contenu des chemins
  touchés ;
- un placeholder jamais hydraté n'a pas d'octets locaux à perdre ;
- une Room physique n'est ouverte qu'à son chemin exact et seulement si le
  dossier porte son propre Worktree du Store (identifiant du Worktree,
  identités du Store et de ses métadonnées) : un autre projet installé à ce
  chemin n'est ni capturé ni supprimé, `--force` compris. L'identité du
  dossier lie ensuite le renommage et la purge à ce dossier-là ;
- le dossier supprimé est d'abord renommé à côté (instantané), puis relu là
  comme par la capture qui vient de finir : un fichier dont l'index garde les
  dates et la taille n'est pas rouvert. L'hôte d'une Room virtuelle est arrêté
  avant ce renommage ; un placeholder intact est alors reconnu sans être
  hydraté, et un refus relance l'hôte. Un fichier modifié ou créé depuis
  refuse le `drop`, `--discard-ignored` compris ; une entrée ignorée le
  refuse aussi, sauf `--discard-ignored`. Le Worktree
  n'est retiré qu'ensuite : un refus remet le dossier à sa place et garde la
  Room. Une retraite publiée puis en échec (synchronisation des métadonnées)
  reste acquise : le dossier reste à côté et le `drop` demande d'être
  relancé. Le dossier est enfin effacé par un processus détaché, qui l'ouvre
  et vérifie son identité avant d'effacer son contenu, et désenregistre d'abord
  une Room virtuelle. Sous Windows, il le
  tient ouvert sans partage de suppression : le dossier ne peut être ni
  renommé ni remplacé. Unix ne permet pas de retenir le nom d'un dossier : le
  contenu y est effacé par le descripteur vérifié (`openat`, `unlinkat`),
  jamais par son chemin, et un dossier mis à sa place garde le sien. Un
  programme resté dans le dossier peut encore y écrire : un fichier changé
  depuis le renommage est gardé, sauf s'il a un autre nom (lien physique), et
  revient au chemin de la Room si rien ne l'a pris. Dans les deux cas, seul un
  dossier vide est ensuite retiré par son chemin. Si un handle ouvert empêche le
  renommage, rien n'est effacé et le `drop` échoue. Un `drop` interrompu
  se reprend en le relançant : un dossier resté à côté revient à sa place ;
  si le Worktree est déjà retiré, le dossier resté à côté qui porte son
  identité est effacé, puis la Room oubliée. Deux `drop` d'une même Room ne
  s'entrelacent pas : chacun tient un verrou propre à la Room et relit son
  enregistrement une fois le verrou pris.

Capture virtuelle, comme la capture ordinaire :

- `.layrsignore` est appliqué, et un chemin ignoré n'est ni lu ni capturé,
  sauf s'il est déjà suivi ;
- les fichiers hachés passent en streaming par blocs de 1 Mio dans un spool,
  sans tout charger en mémoire ;
- une hydratation attend un écrivain exclusif du Store, comme une ouverture
  partagée ; elle ne prend que le verrou partagé et lit chaque manifest à la
  première hydratation du fichier.

Conséquences :

- **Renommer ou déplacer un fichier dans une Room virtuelle est accepté**,
  tant que la cible reste dans la Room ; sortir un placeholder de la Room
  reste refusé. La capture relit, en l'hydratant si besoin, le fichier à son
  nouveau chemin et marque l'ancien supprimé.
- **Le Weave ne lit que les fichiers modifiés des deux côtés**. L'admission
  d'une Step garantit déjà que toute sa clôture est présente.

Le dossier principal est un Worktree comme les autres et garde lui aussi un
index. Un dossier existant sans index en reçoit
un vide, que sa capture suivante remplit. `layrs step --full` et
`layrs status --full` relisent tout sans confiance dans l'index, après un outil
qui réécrit des fichiers en conservant leur taille et leurs dates.

## Écrire dans un dossier

- Une matérialisation prépare ses fichiers, écrit un journal durable, remplace les
  fichiers, puis valide les métadonnées et la fin du journal dans une même
  transaction. Un arrêt laisse l'ancien état avec un journal à reprendre, ou le
  nouvel état.
- Une petite (64 chemins, 16 Mio) tient le Store en exclusif du journal à la
  validation. Au-delà, un bail couvre tout le dossier : il est relu dans la
  transaction finale, et un bail expiré ne valide rien.
- Un dossier vide se remplit avec son propre journal. Une tentative jamais validée
  est renommée à côté, jamais effacée : elle peut contenir des fichiers de
  l'utilisateur.
- Une taille et une date ne prouvent jamais qu'un fichier est inchangé au moment
  de le remplacer : son contenu est relu.
- Une fusion en conflit exige un dossier égal à sa base. Sinon, la résoudre ou
  l'annuler mêlerait les changements de l'utilisateur aux siens.
- Une Room virtuelle est hybride : ses fichiers d'au plus 64 Kio sont écrits puis
  convertis, dans un budget (`LAYRS_ROOM_WARM_BYTES`), parce qu'un placeholder
  coûte plus à ouvrir qu'un petit fichier.

## À venir

Les Rooms virtuelles hors de Windows : FUSE ou overlay sous Linux, File Provider ou
FSKit sous macOS. Rien n'est annoncé avant qualification.
