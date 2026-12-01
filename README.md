# ModLab

ModLab est un gestionnaire de mods pour Windows : un seul endroit pour installer, régler et lancer ses jeux moddés. Il gère aujourd'hui **Skyrim Special Edition** et **Minecraft** (Java).

L'idée : « Cursor pour le game modding ». Un assistant IA qui comprend vraiment le jeu, mais qui ne fait **jamais rien en cachette** : chaque action dit ce qu'elle fait, pourquoi, quels fichiers elle touche, et comment revenir en arrière.

## Pour qui, et pourquoi

ModLab est d'abord l'outil de son auteur et des utilisateurs avancés. L'interface reste simple pour qu'un débutant puisse s'en servir.

Aujourd'hui, moder un jeu veut dire jongler entre plusieurs outils (MO2, LOOT, xEdit, CurseForge, Prism...), faire beaucoup à la main et lire soi-même des journaux. ModLab vise à les remplacer par un seul outil.

La promesse, face aux autres gestionnaires :

| Outil | Sa promesse |
|---|---|
| MO2 | Je contrôle précisément mon installation. |
| Vortex | Le gestionnaire automatise mon installation. |
| CurseForge | J'installe et je maintiens facilement un environnement moddé. |
| **ModLab** | J'automatise, et je garde le contrôle de tout. |

## Ce que ModLab sait faire aujourd'hui

**Organisation**
- Plusieurs **instances** par jeu, et dans chaque instance des **branches** (des variantes de la liste de mods, activables l'une après l'autre). Le dossier de l'instance suit toujours la branche active.
- Import d'un profil MO2 (lecture seule).

**Mods**
- Installer, désinstaller, supprimer, activer et désactiver un mod. Désinstaller revient à l'archive ; supprimer retire aussi l'archive.
- Installateurs **FOMOD** (assistant) pour Skyrim ; reconnaissance et installation automatique des packs (ressources, shaders) pour Minecraft.
- Conflits entre mods et dépendances manquantes ou désactivées.
- **Archives partagées** : un fichier téléchargé n'est gardé qu'une fois, même si plusieurs instances s'en servent. Les archives sont repérées par une empreinte, ce qui évite les doublons.
- Un **navigateur intégré** pour télécharger depuis Nexus, CurseForge, Modrinth ou une URL.
- **Libérer de l'espace** (met à la corbeille les archives inutiles pour jouer) et **Retélécharger** (remet l'archive en place, ou renvoie à la bonne page).

**Corbeille**
- Rien n'est supprimé directement : tout passe d'abord par la **corbeille interne** de ModLab. Elle peut ensuite être **vidée vers la corbeille Windows**, ce qui laisse une dernière chance de récupérer les fichiers.

**Lancer le jeu**
- Skyrim : lancement par **SKSE**, avec **USVFS** (les mods sont vus par le jeu sans être copiés dans son dossier) et un `plugins.txt` propre à l'instance. Détection de SKSE parmi les mods.
- Minecraft : installation des loaders **Fabric, Quilt, Forge et NeoForge** en un clic, recherche ou téléchargement de Java, connexion à un compte Microsoft (ou solo hors ligne), et « Tester le lancement ».
- Une seule partie à la fois, suivie par ModLab ; bouton Arrêter ; rapport en fin de partie.
- **Réglages graphiques** de Skyrim (`SkyrimPrefs.ini`).

**Déplacer sans risque**
- **Déplacer une instance** ou **déplacer le dossier des données** : essai à blanc d'abord, copie vérifiée fichier par fichier, et l'ancien dossier part à la corbeille Windows, jamais supprimé d'office. Les liens physiques sont conservés quand le déplacement reste sur le même disque.

**Assistant**
- Un assistant local qui diagnostique l'état d'une instance (instance vide, mods tous désactivés, mods écrasés...) par des règles. Un petit modèle de langage local est possible en option, seulement pour reformuler.

**Pas encore** : le serveur MCP pour piloter ModLab depuis une IA externe, CurseForge et Modrinth comme sources intégrées, les autres jeux. Le détail de ce qui marche : `.bframe/PRODUIT.md`.

## Les principes

- **Rien n'est supprimé en cachette.** Tout fichier retiré va à la corbeille de ModLab, puis à celle de Windows.
- **Tout est réversible.** Chaque changement sur le disque passe par un plan, une sauvegarde et un retour arrière possible.
- **Le Core ne connaît aucun jeu.** Skyrim, Minecraft et les suivants sont des adaptateurs branchés sur un contrat commun. Ajouter un jeu ne change pas le moteur.
- **Un moteur, plusieurs clients.** L'interface, la ligne de commande et, plus tard, l'IA via MCP passent tous par le même moteur. L'IA n'aura jamais d'accès direct aux fichiers : elle passera par des niveaux de permission (lecture, modification réversible, action dangereuse).
- **Le code fait foi.** Si la doc dit autre chose, on corrige la doc.

## L'architecture en bref

Le **Core** (Rust) est la source de vérité : une base SQLite et un journal d'événements. Les **adaptateurs de jeu** (Skyrim, Minecraft) portent tout ce qui est propre à un jeu. Les **clients** (l'interface de bureau Tauri avec React, la CLI) parlent au Core et à rien d'autre. La couche IA reçoit des faits de l'hôte et ne touche jamais au disque.

Détail : `.bframe/ARCHITECTURE.md`.

## Où sont les choses

| Dossier | Contenu |
|---|---|
| `crates/` | Le moteur Rust, les adaptateurs de jeu (Skyrim, Minecraft), la couche IA, la CLI et l'hôte Tauri : voir `crates/README.md` |
| `ui/` | L'interface React (Vite) et le shell : voir `ui/README.md` |
| `fixtures/` | De faux jeux (Skyrim, Minecraft) pour les tests : voir `fixtures/README.md` |
| `spikes/` | Essais techniques jetables (binding llama, 7z) : voir `spikes/README.md` |
| `.bframe/` | Toute la documentation et la mémoire du projet : voir `.bframe/PROJET.md` |

Règles de travail : `CLAUDE.md`. Règles d'interface : `.bframe/DESIGN.md`.

## Où vivent les données

Au premier lancement, ModLab demande où ranger ses données (mods, archives, corbeille, base). Le choix est retenu dans `%LOCALAPPDATA%\ModLab\settings.json`. Les données ne sont **jamais** dans ce dépôt, et les tests n'y touchent pas : ils tournent sur les faux jeux de `fixtures/`.

## Lancer et tester

Prérequis : Rust, Node.js avec npm, les outils C++ de Visual Studio et WebView2.

```powershell
npm --prefix ui install
```

```powershell
npm --prefix ui run tauri:dev
```

```powershell
cargo test --workspace
```

Toutes les commandes se lancent depuis la racine du dépôt. Avant de valider un changement, voir « Avant de committer » dans `CLAUDE.md`. Pour la CLI, voir `crates/README.md`.

## Aller plus loin

La vision complète, le périmètre et la carte de la doc : `.bframe/PROJET.md`.

## Licence

ModLab est distribué sous licence GPL-3.0 : voir `LICENSE.md`.
