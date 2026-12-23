# Documentation Layrs

Ces documents décrivent les sources actuelles.

| Besoin | Document de référence |
| --- | --- |
| État du projet, prochaine étape et limites | [État courant](STATUS.md) |
| Démarrer le serveur et le Web | [Serveur local](development/local-server.md) |
| Créer un projet, installer et choisir des lenses | [Guide projets et lenses](guides/projects-and-lenses.md) |
| Paquets, signatures, routes et limites des lenses | [Contrat de distribution](contracts/lens-distribution-v1.md) |
| Entreprise, organisations optionnelles, projets personnels et équipes | [Contextes des projets](contracts/project-contexts.md) |
| Utiliser captures, Layers, synchronisation, revues et Git | [Parcours natifs](native-workflows.md) |
| Développer et vérifier une modification | [Développement et tests](development/testing.md), [matrice](development/test-matrix.md) |
| Variables d'environnement | [Liste](development/environment-variables.md) |
| Architecture du moteur | [SCM natif](architecture/scm-v1-target.md) |
| Décisions d'architecture | [ADR](decisions/), dont [Store format 8](decisions/0029-store-format-8.md) ; [journal du conseil](decisions/council-log.md) cité par le code |
| Projections partielles, familles partagées et placeholders | [Contrat](contracts/partial-projections.md) |
| Identité visuelle et parcours attendus | [Refonte](design/redesign/README.md) |
| Couverture réellement livrée de la refonte | [Registre de livraison](design/redesign/03-delivery.md) |
| Limites du moteur et qualification de distribution | [Travail ouvert](plans/open-work.md) |
| Documents et scripts retirés | [Archive](archive.md) |
| Exploiter une instance | [Auto-hébergement](../deploy/selfhost/README.md) |

Les fiches de conception sont des spécifications : une capacité décrite n’est
livrée que si le registre de livraison le confirme. Les ADR et contrats
versionnés conservent leur rôle technique ; leur numéro de version n’est pas
le statut de la livraison.

Un nouvel état modifie `STATUS.md`, le registre concerné ou le travail ouvert. Une
décision qui engage le code va dans un ADR ou dans le journal du conseil. Les
anciens journaux, mesures et points de reprise sont dans l'[archive](archive.md).
