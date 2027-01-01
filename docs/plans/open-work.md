# Travail ouvert

Liste des travaux et des qualifications ouverts. Un point terminé est retiré de
cette page. Le Store et le moteur sont décrits en anglais, comme leur code.

## Qualification et distribution

Neuf critères restent à fermer avant une distribution :

1. **Fusion, plateformes** : Windows et Linux x86_64 sont qualifiés. macOS
   ne se construit pas ; les autres architectures sont refusées à l'exécution.
2. **Fusion, identités** : mêmes octets et mêmes identifiants pour tous les
   profils visés. Acquis pour les textes sous Windows et Linux.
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
- Un clone, une réception ou une publication porte au plus 100 000 objets.
- Ses métadonnées (Steps, dossiers, manifestes) tiennent dans 256 Mio.
- Une publication porte au plus 10 000 Steps, un Space 100 000.
- Une première publication envoie une requête par objet.
- Un Space publié en plusieurs parties peut dépasser ce que porte un clone :
  reste `layrs remote clone-partial`, limité à 100 000 chemins.
- Un projet dont un Layer a plusieurs têtes ne se clone pas avant leur réunion.
- Un marker masqué après sa publication revient à la réception suivante.
- Le clone d'un projet dont la tête porte un conflit reste un dossier vide
  jusqu'à la résolution, même pour les fichiers sans conflit.
- Après un `room drop`, un `undo` du projet remonte avant ce que la Room lui a
  laissé : plus aucun Layer ne mène à son dernier Step. `redo` l'y remet, et
  `weave` prend l'ID que le `drop` a donné.
- Un `room new` tué entre l'enregistrement du dossier et celui de la Room laisse
  un dossier que `layrs worktree list` montre et qu'aucune Room ne peut reprendre.
- Un `room new` qui renonce laisse aussi son dossier si le projet est occupé plus
  de deux minutes de suite : supprimer ce dossier, puis relancer la commande. Si
  elle dit alors que le dossier en recouvre un autre, donner un autre `--dir`.
- Un `room new` refusé après la création de sa Layer la laisse vide, et la Room
  suivante du même nom en prend une autre (`room/NOM-2`).
- Depuis un dossier qui ne suit pas une Layer, son nom et `weave` peuvent désigner
  deux Steps : après un `receive` dans une Room, `history main` montre celui du
  projet et `weave main` prend celui reçu ; après un `undo` du projet, `weave`
  ramène dans la Room le Step annulé si elle l'avait déjà vu. Quand plus aucun
  dossier ne suit la Layer, `history` y montre aussi ce Step annulé.
- Un `redo` refusé pour des fichiers qu'il écraserait a déjà mis les modifications
  du dossier dans l'historique, sans le dire : `undo` après le `redo` suivant les
  ramène.
- Deux Rooms dont les fichiers sont des liens physiques entre elles seules, puis
  supprimées en même temps : un des dossiers peut revenir, entier, sans sa Room.
- Une commande longue (`layer use` de milliers de fichiers) refuse après
  quelques secondes si d'autres enregistrent sans arrêt dans le même dossier. Une
  Room par agent l'évite.
- Rien ne se fusionne dans une Room virtuelle : seul son hôte écrit ses fichiers.
- Une fusion vers une Layer dont le dossier a été supprimé à la main part de ce
  que le projet en voit. Le travail capturé là-bas depuis reste à part :
  `layrs weave LAYER --into LAYER`, dans le projet, l'y ramène.
- Un clone partiel demande ses fichiers un par un.
- Un téléchargement relancé recommence. Seul garde ses octets reçus un objet
  coupé en route, demandé à part (fichier de plus de 1 Mio, clone partiel) et
  sans compression.
- Une fusion garde en mémoire au plus 256 Mio de fichiers à la fois, et en écrit
  autant : un fichier changé des deux côtés que ce qu'il en reste ne contient pas
  est en conflit entier, comme un texte dont les versions passent ensemble
  16 777 216 fins de ligne. Un conflit de texte l'est aussi, sans blocs, si le texte
  n'est pas en UTF-8, s'il a plus de 4 096 blocs ou si les textes en conflit de la
  fusion passent 64 Mio avec leurs parties : un texte de plus de 16 Mio, par exemple.
- Quand une ligne est deux fois dans un texte et que chaque côté en retire une autre,
  la fusion retire les deux, comme `git` : chacune a été supprimée.
- Le temps d'une fusion de textes n'est borné que fichier par fichier : 40 fichiers
  de 20 000 lignes presque toutes répétées, dont une sur cinq change de chaque
  côté, prennent environ 20 secondes.
- Avec plusieurs ancêtres communs, ils sont fusionnés d'abord entre eux, dans l'ordre
  de leurs identifiants : le résultat est le même partout, mais un autre ordre
  pourrait mettre d'autres lignes en conflit.
- Une personne règle un conflit entre X et Y et garde X ; de l'autre côté, une autre
  change X en Z. Avec un ancêtre commun, la fusion donne Z sans conflit, comme `git` :
  garder X était un choix contre Y, pas contre Z. Avec plusieurs, c'est un conflit : la
  fusion ne distingue pas ce cas d'un choix qui serait perdu. Sur des histoires tirées
  au hasard, environ 0,1 % des fichiers changés des deux côtés sont ainsi en conflit
  entier, et jusqu'à 0,2 % quand toutes leurs lignes se touchent. Sur des histoires
  tirées au hasard où chacun reste dans ses lignes, aucun ; mais c'est une mesure, pas
  une garantie. Exemple : sur un texte de 40 lignes, `main` change la ligne 4 (A),
  ajoute `return None` après la 5, puis le retire ; `sud` ajoute `return None` après la
  34 (B), puis le retire ; `main` prend B et `sud` prend A. Fusionner les deux met le
  fichier en conflit, et `git` non : une ligne ajoutée compte où qu'elle soit, car elle
  a pu être déplacée. De même, après avoir réglé un conflit sur un fichier entier, une
  fusion suivante peut en donner un de trop.
- Entre deux côtés, celui qui est revenu exactement à ce que tous les ancêtres communs
  avaient compte comme n'ayant rien changé, comme dans `git` : la fusion prend ce que
  l'autre a changé. Exemple : deux personnes annulent le même Step avec `revert`, en
  conflit ; l'une garde le texte qu'elle avait, l'autre prend l'ancien ; la fusion donne
  l'ancien.
- Deux personnes écrivent chacune la même ligne, ou le même fichier ; leur travail est
  réuni ; une troisième, qui n'a que celui de la première, retire cette ligne. La fusion
  la retire, sans conflit, comme `git` : rien ne dit plus qu'elle a été écrite deux
  fois. Quand plus de deux têtes sont réunies d'un coup, c'est un conflit.
- Deux personnes rangent, chacune de son côté, les mêmes lignes dans le même ordre ; une
  troisième, qui a reçu le travail de la première, change cet ordre. Réunies d'un coup,
  les trois têtes donnent le nouvel ordre, comme `git`, ou un conflit : cela dépend de
  leurs identifiants. Aucune ligne ne se perd. Exemple : un fichier a un bloc `b` de six
  lignes puis un bloc `a` de cinq ; `lea` met `a` devant et retire deux lignes de `b` ;
  `sud` fait de même, en deux Steps ; `est`, qui a reçu le Step de `lea`, met une ligne
  de `a` à la fin : elle peut y rester sans conflit.
- Quand deux têtes sur trois ou plus renomment un fichier, chaque nom peut être un conflit
  à part, qui ne dit rien de l'autre : en garder deux donne deux fichiers, n'en garder
  aucun retire le fichier.
- Une ligne déplacée est une ligne retirée et une ligne ajoutée, comme dans `git` : si
  l'autre côté la retire, elle reste à sa nouvelle place. Avec plusieurs ancêtres
  communs, elle peut aussi être deux fois dans le résultat, à l'ancienne place et à la
  nouvelle, là où `git` donne parfois un conflit. Exemple : les ancêtres ont `p b a` et
  `p a b` ; un côté a retiré `b` en réglant un conflit, puis l'a remis en tête (`b p a`),
  l'autre a `p a b` ; le résultat est `b p a b`.
- Avec plusieurs ancêtres communs, quand une ligne est présente deux fois et qu'un côté
  en retire une copie, ce retrait peut ne pas être suivi, sans conflit, là où `git` en
  met un. Exemple : on part de `a a` ; P écrit `a p a`, Q écrit `p a a`, R retire après P
  le premier `a` (`p a`). Un côté fusionne P et Q (`p a p a`), prend R en gardant tout et
  ajoute `A` ; l'autre, après R, retire `p`, puis prend Q (`p a`). Le résultat est
  `p a p a A` : le `p` retiré est là. Compter les copies le verrait, mais mettrait en
  conflit une personne qui retire un `}` et une autre qui en ajoute un ailleurs.
- Quand chaque côté ajoute un fichier du même nom, l'un vide et l'autre non, la fusion
  prend celui qui a un texte, sans conflit, comme `git`. C'est aussi le cas après un
  déplacement : `main` et `lea` ont le même conflit dans `f` ; `main` le règle avec un
  fichier vide, `lea` avec `q` ; chacun renomme `f` en `g` ; le résultat est `g` avec `q`.
- Avec plusieurs ancêtres communs, un seul qui a un conflit, ou plus de deux têtes,
  savoir si un choix serait perdu demande de lire l'historique depuis ces ancêtres. Un
  dossier de 5 000 fichiers que 500 Steps ont changé y ajoute environ une seconde. Un
  texte de 20 000 lignes que 60 Steps ont changé y ajoute environ une seconde, un de
  100 000 lignes et 40 Steps, cinq secondes et 280 Mio (sur une machine occupée). Pour
  une fusion passée qui avait elle-même plusieurs ancêtres, les textes réunis entre
  eux, 64 au plus, restent en mémoire, hors de la limite de 256 Mio, le temps de la
  relire. Avec plus de deux têtes, l'historique est relu à chaque tête réunie : trois
  têtes qui ont chacune 60 Steps sur ce texte de 20 000 lignes y ajoutent trois
  secondes, cinq têtes neuf secondes ; 64 têtes sur 1 000 fichiers, un quart de
  seconde.
- Après deux ancêtres communs, un fichier déplacé d'un côté est en conflit avec
  un fichier de même contenu que l'autre côté ajoute.
- Une fusion refuse un conflit de renommage de plus de 4 096 chemins : par
  exemple des milliers de fichiers vides déplacés d'un côté, l'un d'eux modifié de
  l'autre.
- Sous Windows, liens symboliques et mode exécutable ne sont pas matérialisés.
- Sous Windows, une fusion qui ne change que la casse d'un nom est refusée quand
  un fichier y devient aussi un dossier, ou l'inverse, et dans une copie
  partielle.
- Un Store a besoin de liens physiques : pas d'exFAT.
- Un dossier porte au plus 262 144 entrées directes : fichiers, liens et
  sous-dossiers non vides.
- Un fichier qui change pendant sa lecture fait relire tout le dossier, et non lui
  seul.
- Le pont Git refuse LFS, les sous-modules et les historiques non
  représentables. Voir son [README](../../crates/layrs-git-bridge/README.md).
- Pas de stockage S3 : un second stockage doit tenir l'[invariant 68](../contracts/sync-v3/invariants.md).
- Pas de GC en ligne, de suppression d'historique ni d'ordonnanceur CI hébergé.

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

## Store and engine

- `layrs store repair`, and a state for a pack declared lost.
- Check the free space before a large write, and decode large binary Trees as a
  stream.
- Direct fast-forward: bound the open files, use the index proofs in the
  precheck, reuse prepared files between retries, add fault points.
- An interrupted write that a recovery finished keeps its attempt folder.
- One index per Worktree instead of the change index and the status view.
- Incremental Room capture, only with an observer proven complete.
- A dropped Room keeps its Layer: `room new` takes 0.1 s on a new project and
  0.4 s after 350 Rooms.
- `room drop` compares the folder with what the Store recorded, without reading
  each block back: only `layrs doctor` finds a pack damaged after it was written.
