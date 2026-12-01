---
titre: Tâches
description: Ce qu'il y a à faire, du plus proche au plus lointain.
maj: 2026-11-28
---

# Tâches

Une case par tâche, avec son sujet entre parenthèses.

## Maintenant

Logique éparpillée — sortir la logique de la couche Tauri (plan validé le 2026-11-28). Chaque lot : analyse ciblée → validation de Benjamin → tests de caractérisation → déplacement → vérifications (fmt, clippy, check, test, build) (Revue d'architecture) :
- [x] 2026-11-28 : A. Lecture → Core (registre des jeux, chemins, conflits, configs, dépendances) et adaptateur Skyrim (plugins, archives, sauvegardes) ; ≈ 385 lignes sorties de l'hôte, 28 tests ajoutés, CLI alignée sur l'interface. Essai manuel dans l'app à faire par Benjamin. Reste : fusion des 3 copies de `ToolClassifyQuery` (avec A2)
- [x] 2026-11-28 : A2. Lectures restantes → Core (tableau Mods, faits de l'assistant, dossier réel d'une instance, une seule requête de classement) et adaptateur Minecraft (contenu) ; 18 tests ajoutés. Non commité : attend l'essai de Benjamin (dont un lancement Skyrim). Les 2 copies de racine d'instance de `paths.rs` restent pour le lot B
- [x] 2026-11-28 : B. Chemins → Core (`game_locations`, `game_paths`, `instance_root`, `download_dirs`, `dir_listing`) et adaptateur Skyrim (scan vanilla) ; ≈ 870 lignes sorties de l'hôte ; ordre sûr des écritures de chemin, refus des dossiers système, rattrapage au démarrage tolérant, journal des chemins de jeu ; 594 tests. Non commité : attend l'essai de Benjamin
- [x] 2026-11-28 : Écran : Réglages → Jeux ne montre plus rien de propre à une instance ; dossier d'instance, `mods/` et `config/` en lecture seule dans Mon jeu avec « Ouvrir le dossier » ; commité et poussé (`f6943bf`)
- [x] 2026-11-28 : C1 (faille destination FOMOD corrigée, 610 tests, essayé par Benjamin : mod simple, FOMOD, jar). Installer → Core (orchestration, un seul `mod_dir`, contrôle « encore archivé ») et adaptateur Skyrim (présentation FOMOD) ; n'accepter que le dossier temporaire prévu (faille) ; sans changer le comportement. Tests : FOMOD, inspection d'archive, échec du commit, dossier hors zone refusé
- [x] 2026-11-29 : (essayé par Benjamin sur SMIM) Bug : gros téléchargements coupés (minuteur de 25 s dans `useDockSpace.ts`), attendre la taille annoncée, refuser une archive incomplète à l'installation avec un message clair (décision du 2026-11-28)
- [x] 2026-11-29 : (622 tests, essayé par Benjamin ; + badge État aéré, colonne État 64 px, FOMOD : clignotement au survol et ligne restée active corrigés) Avancement à l'écran : « reçu / total » dans Taille, pourcentage dans le badge État pendant le téléchargement et l'installation (décision du 2026-11-29)
- [x] 2026-11-29 : Archives partagées (rattaché à F, décision du 2026-11-29), commité avec les retouches d'interface du jour :
  - [x] 2026-11-29 : AP0 (16 tests, 638 au total, non commité ; la suppression définitive du doublon n'est pas testable sans toucher au code : couverte en AP2). Tests de caractérisation (doublon `(2)`, dédup nom+taille, lien registre perdu, `classify_tree`, archive coupée acceptée, Supprimer Skyrim garde l'archive)
  - [ ] (code fait le 2026-11-29, contre-vérifié, 659 tests ; reste : essai de Benjamin sur sa vraie base, commit avec AP0) AP1. Table des archives + module Core seul responsable (`archives.rs`), migration sans empreinte, copie de sécurité `modlab.db.before-archives.bak`
  - [ ] (code fait le 2026-11-29, 681 tests, non commité ; reste : essai, doublon dans une même instance) AP2. Empreinte en fin de téléchargement, doublons écartés, corbeille au lieu de `remove_file`, « Vérification »
  - [ ] (code fait le 2026-11-29, contre-vérifié et corrigé, 730 tests ; reste : écart « ligne installée en double gardée » à valider, essai, commit) AP3. Empreinte de l'existant en arrière-plan, fusion des doublons, archives manquantes / à retélécharger
  - [x] 2026-11-29 : (corrigé après un 1er essai raté, essayé par Benjamin ; reste : commit) AP4. Packs Minecraft : point du contrat « à quelle page », règle de classement unique, installation automatique + notification, Mods / Packs & shaders séparés
  - [ ] (code fait le 2026-11-29 avec la correction « une ligne par instance », 694 tests ; reste : essai de Benjamin, l'annulation WebView2 n'a pas été vue en vrai) AP5. Repérer un fichier déjà connu avant de le télécharger
- [ ] Dossiers installés Skyrim partagés entre instances (mêmes choix) : sous-lot à part, après Archives partagées
- [x] C2 (décisions « lot C2 », « Corbeille (exception) », « Retélécharger » du 2026-11-29) : C2-0 tests de caractérisation (fait le 2026-11-29, 768 tests, non commité) ; C2a Supprimer/Désinstaller dans le Core + bugs Minecraft (`.jar.disabled` laissé, archive `.jar` renommée par Activer, archive `.jar` partagée à la corbeille, pack au registre vide laissé dans l'instance) + extraire le corps de `delete_mod` hors Tauri et prendre le verrou du mod ; C2b Activer ; C2c Vider la corbeille (+ suppression définitive sur demande, et mettre à jour la règle « jamais rien supprimer » de `CLAUDE.md` / `AGENTS.md`) ; C2d Libérer de l'espace + bouton Retélécharger (lien de la version exacte enregistré). Ancien détail : Désinstaller, supprimer, activer → Core / adaptateurs ; Supprimer n'agit que sur l'instance, fichiers à la corbeille quand plus aucune instance ne s'en sert ; suppression avec plan complet ; retrait du code en double après recopie de ses tests ; bouton « Vider la corbeille » (vers la corbeille Windows) ; bouton « Libérer de l'espace » (archives Skyrim déjà installées)
- [x] C3 (décision « Minecraft (lot C3) » du 2026-11-30) : C3-0 tests de caractérisation ; C3a lien physique + packs posés sans extraction + jars déplacés + registre `placed/` borné à l'instance ; C3b `sync_branch_files` dans le Core (multi-jars), au changement de branche et dans `prepare_minecraft_launch` ; C3c Supprimer au clic droit dans Packs & shaders, corbeille pour `loader_install` (1144, 1155), `mcmod.info`, blocage Skyrim/Minecraft corrigé. Ancien détail : Minecraft : synchroniser les fichiers du dossier de l'instance sur la branche active (au changement de branche et avant de lancer ; tous les jars d'un mod multi-jars) (décision du 2026-11-30) ; lien physique téléchargements ↔ instance (copie si autre disque) ; packs et shaders posés directement au bon endroit ; supprimer ne dépend plus de l'extension (`.jar`/`.zip`) ; retour arrière du renommage activer/désactiver ; liste des fichiers posés bornée à l'instance ; une seule façon d'installer un jar (CLI et interface) ; boutons de la page Packs & shaders ; reconnaître les très vieux mods Forge (`mcmod.info`) ; `loader_install.rs` (l. 810, 821, 1144, 1155, 1158, 1411) et `engine.rs:235,246` (Skyrim) suppriment encore pour de bon : à passer par la corbeille (C3 / lot E)
- [ ] À rediscuter : bloquer installer/désinstaller pendant une partie (Minecraft)
- [x] D (fait le 2026-11-30, décisions « lot D », « lot D2 », « Corbeille (lot D3) », « lots D4-D5 »). Instances et imports : créer, supprimer, restaurer, imports MO2 et Minecraft, révisions → Core / adaptateurs. Inclure : la création d'instance enregistre avant de créer le dossier (`loadouts.rs:79`, `:295`), même ordre sûr que le lot B ; nouvelle action « Déplacer l'instance » (déplace les fichiers, réversible) ; même fonction du Core pour déplacer toute la racine des données (réécriture des chemins absolus et relatifs en base, essai à blanc, copie, vérification, bascule, ancien gardé), puis déplacer les données de `crates/modlab-ui/.modlab-dev` (≈ 23,6 Go, corbeille comprise) vers l'emplacement choisi (décision du 2026-11-29) ; choix du dossier de données au premier lancement, retenu dans un fichier de réglages Windows, plus de `F:\ModLab` codé en dur ni de `.modlab-dev` deviné selon le dossier de lancement (décision « Installation et données » du 2026-11-29) ; « Ouvrir le dossier » refuse un dossier hors des zones autorisées de l'hôte (cas d'une instance déjà déplacée sur un autre disque) : à régler avec « Déplacer l'instance »
- [ ] E. Lancement : lancer, suivre, arrêter, réglages graphiques → adaptateurs (nouvelle partie du contrat des jeux)
- [ ] F. Téléchargements : nommage et rangement des fichiers → Core
Restent dans Tauri : navigateur intégré, compte Microsoft, PowerShell, fenêtres et dossiers, vérification des chemins IPC, assistant IA (gelé).

Refactor 2026-11-25 :
- [x] 1. Ménage : UI (code mort, classes CSS mortes) et Rust (thiserror retiré de modlab-ui, serde_json en dev-dependency, [workspace.dependencies], en-tête core, .gitignore sans src-tauri, test archive perso retiré) (fait 2026-11-25)
- [x] 2. Factorisation UI : Dialog commun, table canaux unique, ligne de chemin unique Réglages/Mon jeu, Button/états vides (fait 2026-11-25)
- [x] 3. Un seul calcul de chemins + même racine CLI/UI : `fuse_path` unique ; `mods_location` / `config_location` sur GameAdapter ; `resolve_data_root` partagé CLI et UI (MODLAB_DATA_ROOT, sinon F:\ModLab si la base est là, sinon .modlab-dev) (fait 2026-11-25)
- [x] 4. Source unique de détection SKSE (fait 2026-11-25)
- [x] 5. Découpage mécanique de modlab-ui/src/lib.rs en commands/ (mods, paths, loadouts, browser, downloads, settings, launch, assistant, shell) (fait 2026-11-25)
- [ ] 6. Sécurité fichiers : install et désinstall en transaction (fait 2026-11-25) — dossier de mod renommé dans `<racine>/trash/`, install préparé à côté puis rename, rollback si échec. Lancement SKSE (copie, USVFS, plugins.txt) encore hors cycle ; `sync_engine_mod_direct_install` aussi
- [ ] 7. (reporté) Types TS générés depuis Rust

Mon jeu — livrable 1 :
- [x] 2026-11-25 : Mémoire et décisions (Mon jeu)
- [x] 2026-11-25 : Chemins Core (`game_paths` / getGamePaths) : jeu, mods installés, téléchargements, configs/.ini (Mon jeu)
- [x] 2026-11-25 : Détection SKSE Core : par le nom et le site, plus `open_external_url` ; install par instance, comme un mod ; pas de bibliothèque centralisée (Mon jeu)
- [x] 2026-11-25 : UI boutons outils : SKSE et LOOT — installé → actif ; absent → grisé, clic = page officielle ; après téléchargement, détection → Mods → install dans l'instance (Mon jeu)
- [x] 2026-11-25 : UI chemins branchés sur le Core (Mon jeu)
- [x] 2026-11-25 : Scan vanilla Core (`game_vanilla_scan`) : lecture seule, lister les excès et les configs à part, aucun nettoyage automatique (Mon jeu)
- [x] 2026-11-25 : Brancher l'UI vanilla sur `game_vanilla_scan` (Mon jeu)
- [x] 2026-11-25 : Contrôle vanilla : résumé et bouton Nettoyer, plan des extras Data, sans effacement (Mon jeu)

Hors de ce livrable : versioning de la bibliothèque, centralisation de SKSE.

Refonte de la barre de gauche :
- [x] 2026-11-24 : Étape 1 : composants communs (bouton icône en deux tailles, ligne de barre, titre de section sans chevron, pastille de canal)
- [x] 2026-11-24 : Étape 2 : haut de la barre (nom, Jouer, Partager)
- [x] 2026-11-24 : Étape 3 : sections et arbre des jeux
- [x] 2026-11-24 : Étape 4 : retirer « aperçu navigateur » du profil
- [x] 2026-11-24 : Étape 5 : tableau de bord par instance
- [x] 2026-11-24 : Grille de 9 pixels dans le pied de la barre pendant qu'une instance tourne
- [ ] Regarder la barre et le tableau de bord à l'écran, puis commit si ça va (Refonte de la barre de gauche)

Lot 1 — Skyrim vraiment jouable (Bilan de la Phase 2) :
- [x] 2026-11-24 : Vérifier sur le web l'ordre de `modlist.txt` de MO2, `plugins.txt`, SKSE. Résultat : dans MO2 la 1re ligne de `modlist.txt` gagne les conflits, donc l'import ModLab est inversé (à corriger avec l'ordre des mods)
- [x] 2026-11-24 : Corriger l'installation des archives qui contiennent un dossier `Data/`, avec un test (`place_content` dans `installer.rs`)
- [x] 2026-11-24 : Écrire `plugins.txt` (ordre + actifs) pour l'instance, lié par USVFS comme MO2 ; page Plugins montre l'ordre réel (`plugins.rs`, bibliothèque `esplugin` de LOOT). Liaison réelle non testée sans le jeu
- [x] 2026-11-24 : Réparer SKSE : détection par les fichiers et la version, plugins SKSE par USVFS, copie à la racine avec sauvegarde, refus clair, lancement non bloquant, bilan après partie (`skse.rs`, `engine.rs`). Non testé en jeu
- [x] 2026-11-24 : Réordonner les mods (cycle sûr, glisser-déposer, Alt+flèches) et corriger l'import MO2 inversé. Les instances importées avant gardent l'ordre inversé : ré-importer
- [x] 2026-11-24 : Contre-vérification du lot 1 (aucun défaut bloquant) ; version de SKSE vérifiée avant toute copie
- [ ] Essai en jeu par Benjamin : lancer depuis ModLab, lire le bilan SKSE et la page Plugins. Bloqué tant que `usvfs_x64.dll` (MO2) et le disque F: ne sont pas trouvés sur ce PC
- [ ] Vérifier le nom `VirtualLinkFile` sur la vraie `usvfs_x64.dll` et traduire l'erreur en français (Bilan de la Phase 2)
- [ ] Réinstaller les mods installés avant le 24 nov. (rangés en `Data/Data`) et ré-importer les instances MO2 (ordre inversé) (Bilan de la Phase 2)

Look de l'interface (unslop) :
- [x] 2026-11-24 : Commit local du lot 1 après vérifications (`dd951f5`, `7b33f40`) ; tri des versions SKSE dans le message d'erreur
- [x] 2026-11-24 : Installer unslop pour ce projet ; passe unslop sur `ui/src/` (espacements, contrastes, tailles de texte, icônes, rayons, animations), build OK
- [x] 2026-11-24 : Recherche (règles des logiciels + études) et document `docs/design/regles-interface.md`
- [x] 2026-11-24 : Densité confortable + réglage Compact (Réglages → Apparence), texte 14/12, finitions shadcn
- [x] 2026-11-24 : Un seul bouton principal, infobulles avec raccourcis réels (composant `Tooltip`), états vides courts, barre de statut jeu / instance
- [x] 2026-11-24 : Commit et push de l'interface, des docs et du lot 1 (`dd951f5` à `e7de272` sur `origin/master`)
- [ ] Brancher le choix de thème Clair/Sombre/Auto et « Taille de police » des Réglages (boutons sans effet aujourd'hui)
- [ ] Raccourci « ⌃Q » affiché pour Quitter sans gestionnaire ; bouton « Console » du composeur sans action ; « Skyrim en cours » écrit en dur dans la barre de statut (`SidebarFooter.tsx`)
- [ ] Raccourcir les encadrés « Ce que le Core ne suit pas encore » (tableau de bord) et l'explication des Mondes
- [ ] Vérifier les écrans non vus : thème clair, Minecraft, Santé, Sauvegardes, dialogues
- [x] 2026-11-24 : CLAUDE.md : l'appli `ui/` est la référence visuelle, la maquette devient un historique
- [x] 2026-11-28 : Aligner sur cette règle les anciens docs et `.bframe/PROJET.md` — fait par la refonte de la doc (anciens docs en archive)
- [ ] Icône soleil pour le thème « Clair » (aujourd'hui une étincelle) ; police dédiée (Geist ou IBM Plex Sans) seulement si Benjamin le veut

Défauts relevés par la contre-vérification, pour le lot 2 (Bilan de la Phase 2) :
- [ ] Fermer ModLab pendant une partie : demander confirmation, et retrouver la session au redémarrage (`lib.rs` `launch_skse`)
- [ ] `_ResourcePack.esl` : confirmer s'il est implicite comme les officiels (`plugins.rs`)
- [ ] Chemin `Plugins.txt` selon l'édition (Steam, GOG, Epic)
- [ ] Manifeste SKSE : garder la plus ancienne sauvegarde ; ne retirer l'enregistrement qu'après restauration ; verrou commun case à cocher / lancement
- [ ] `import_mods` dans une instance non vide : positions en double

## Ensuite

- [ ] Lot 2 — socle multi-jeux : contrat de jeu étendu, code Skyrim sorti de l'app, corbeille réelle, toutes les actions dans le cycle sûr (Bilan de la Phase 2)
- [x] 2026-11-26 : Création d’instance Minecraft — modal nom + cascade MC/loader/version, unicité, ensure vanilla avant loader non-vanilla (Minecraft utilisable)
- [x] 2026-11-26 : Lot 3 partiel — case activer Minecraft : rename `*.jar` ↔ `*.jar.disabled` (`instance::set_mod_enabled`), UI `set_mod_enabled` branchée (Minecraft utilisable)
- [ ] Lot 3 — reste : mods synchronisés, navigateur Modrinth. Install drop-in jar déjà en place (décision 2026-11-25) (Minecraft utilisable)
- [ ] Gérer les fichiers posés à côté de `Data/` dans une archive (ENB, `d3d11.dll`) : aujourd'hui perdus à l'installation (Bilan de la Phase 2)
- [ ] Savoir où est la vraie modlist et créer `F:\ModLab` (Bilan de la Phase 2)

- [ ] Trancher le sort du travail non enregistré et des deux branches locales (Travail non enregistré)

- [x] 2026-11-28 : Rapport communauté rangé en archive, renvois de `ui/` corrigés vers `VISION.md` (refonte de la doc) (Direction communauté)
- [x] 2026-11-28 : Dossiers d'images : `img/` supprimé (images des jeux, plus utilisées), images de doc en archive (Rangement des docs)

## Plus tard

- [ ] Lancement Skyrim : la préparation (copie SKSE, liaison USVFS de tous les mods) tient le verrou de la base ; la fenêtre peut se figer quelques instants pendant ce temps. Libérer le verrou pendant les entrées-sorties (relecture E1-E3, 2026-11-30)
- [ ] Déplacements, deux trous de plantage restants (aucune perte, ancien gardé) : plantage entre le renommage sur un même disque et l'écriture de la base (la base pointe l'ancien nom) ; plantage après la copie complète et avant le réglage (copie non référencée à la destination, à vider à la main). `moves-in-progress.json` peut servir à les réparer au démarrage (relecture D4/D5, 2026-11-30)
- [ ] `.exe` de lancement rapide dans le dossier du projet (version compilée + raccourci qui pointe vers le dossier de données) ; à refaire après chaque lot ; jamais ouvert en même temps que `tauri dev`. Repoussé par Benjamin le 2026-11-30, de préférence après le choix du dossier de données (lot D)
- [ ] Corbeille interne sur un autre disque que l'instance : l'envoi à la corbeille (simple renommage) échoue ; depuis C3c, réinstaller Forge/NeoForge par-dessus échoue alors avec le message de la corbeille (avant : suppression définitive). Prévoir une corbeille par disque ou un déplacement copie+vérif (lot D, avec la racine des données)
- [ ] Corbeille : un fichier à deux noms (archive + lien physique d'une instance Minecraft) est compté deux fois dans la taille de la corbeille et l'estimation de place Windows (faux « pas assez de place » possible). Demande de lire l'identité du fichier Windows (relecture C3a, 2026-11-30) (Archives partagées)
- [ ] Minecraft : `retract` ne reçoit pas la racine de l'instance ; le registre est validé par la forme du dossier (mods, config, saves…), pas par la vraie racine. Changer le contrat du Core si besoin (relecture C3a, 2026-11-30)
- [ ] Éditeur de fichiers dans le panneau de droite (arbre du dossier de l'instance, ouvrir et modifier ; écriture sécurisée : copie avant d'écraser, refus hors du dossier de l'instance) + bouton dossier dans la barre de titre. Après la phase de stabilisation (décision du 2026-11-29) (Panneau de droite)
- [ ] Accélérer les dépendances d'un mod : aujourd'hui toute la branche est recalculée pour un seul mod (`mod_dependencies`) (Revue d'architecture)
- [ ] `.claude/launch.json` garde une config « maquette » (python, port 5502) alors que la maquette n'existe plus ; `tauri-dev.log` traîne à la racine (ignoré par Git) (Rangement des docs)
- [ ] Commentaires du code avec d'anciens numéros de section (« §5 », « §6 », « §7.2 » de l'ancienne architecture) : les aligner sur `ARCHITECTURE.md` (`ui/src/api.ts`, `modlab-ui/src/commands/*.rs`, `transaction.rs`, `loadout.rs`, `modlab-ai`, `minecraft/instance.rs:26`) (Revue d'architecture)
- [ ] Rendre le script `tauri:dev` de `ui/package.json` portable : il contient des chemins `C:/Users/planc/...` en dur (Bilan de la Phase 2)
- [ ] Vérifier deux écarts relevés par l'audit du 6 nov. : commentaire périmé dans `crates/modlab-core/src/lib.rs`, chemin `C:/Users/planc` dans `ui/package.json` (Rangement des docs)
- [ ] Ajouter un test d'intégration de la CLI, qui n'en a aucun (Bilan de la Phase 2)

## Fait

- [x] 2026-11-25 : installeur guidé FOMOD complet (5 types de groupe, typeDescriptor/dependencyType, flags, étapes invisibles, order, images module et options, conditionalFileInstalls, priority, récapitulatif ; choix recalculés côté Rust). Reste : `moduleDependencies`, recochage d'une option devenue Recommandée. Pas encore cliqué dans l'app.

- [x] 2026-11-25 : table Mods — Pri. triable (glisser autorisé en ordre croissant), filtre cyclique sur État, Version non triable, colonne Jeux (version du jeu, loader Minecraft, plage si plusieurs versions). Renommage étendu (Nexus avec jeton, manifestes jar Fabric/Quilt/Forge/NeoForge prioritaires, `loaders` persisté), rejoué au chargement de branche ; tout mod sans indice passe en « Autre ».

- [x] 2026-11-25 : catégories remplies à l'ouverture d'une branche (mots-clés nets, contenu d'archive, manifestes Minecraft, petite table de mods connus) ; une ancienne valeur sans source hors de la liste du jeu (« uu ») est recalculée. Clippy à zéro avertissement.

- [x] 2026-11-25 : installation routée par l'adaptateur du jeu (plus d'installeur Skyrim en dur). Minecraft : jar drop-in, zip → jars / resourcepacks / shaderpacks ; un dossier par instance `<data root>/instances/minecraft/.<slug>` (mods, config, resourcepacks, shaderpacks, saves), chemin mémorisé. Reste : lancer Minecraft sur ce dossier (profil du launcher, fichier hors dépôt → demander) ; anciens jars du `.minecraft` global non déplacés.

- [x] 2026-11-25 : colonnes Taille (`mod_.size_bytes`, persistée) et Date (date de téléchargement `downloaded_at`, posée au lancement ; mois + année, jour en infobulle ; Info montre Téléchargé le et Installé le) sur Mods. Tri d'affichage par clic d'en-tête (Mod, Version, Taille, Date, Catégorie), priorité inchangée, glisser coupé pendant un tri, mémorisé par jeu.

- [x] 2026-11-25 : installations et commandes longues hors du thread UI (`spawn_blocking`, verrou SQLite limité à la transaction, pastille « Installation… », double clic refusé). À essayer sur un gros mod.
- [x] 2026-11-25 : métadonnées par couches avec provenance par champ (`field_sources`), motif de nom Nexus (`SkyUI-12604-6-11-…` → SkyUI 6.11), fomod/info.xml et meta.ini. Titre de page non lu (reste ouvert).
- [x] 2026-11-25 : catégories fixes par jeu avec icône (Skyrim 15, Minecraft 13), choix manuel marqué `user`.
- [x] 2026-11-25 : pastille « Dépendance inactive / manquante » dans État (masters Skyrim, DLL SKSE, ids Minecraft) ; résolution par l'adaptateur.

- [x] 2026-11-25 : pourcentage de téléchargement en direct dans la colonne État et le panneau Téléchargements (écouteur WebView2 `download://progress`, Mo reçus si taille inconnue). Pas encore essayé sur un vrai téléchargement.
- [x] 2026-11-25 : croix « Fermer le panneau » en haut à droite du panneau droit à onglets.

- [x] 2026-11-13 : README « Lancer et tester », build UI et mise en forme Rust réparés, 4 commits poussés sur GitHub (`ea8fc76`) (Rangement des docs et passage à bFrame)
- [x] 2026-11-13 : nettoyer 2brain, ranger docs/, remonter idées et décisions, contre-vérifier, écrire le rapport (Rangement des docs et passage à bFrame)
- [x] 2026-11-13 : poser bFrame et cadrer le projet (Cadrage)
