# ModLab

Gestionnaire d'environnements de jeu personnel : Skyrim d'abord, multi-jeux ensuite. Interface épurée et moderne.

## Source de vérité

- Le code fait foi. En cas de divergence, corrige la doc.
- Lis `.bframe/ETAT.md`, puis la carte « Où est quoi » de `.bframe/PROJET.md`.
- Ne lis jamais `.bframe/archive/**`, sauf demande explicite de l'humain. La réponse est `.bframe/DECISIONS.md`.
- Une proposition qui s'écarte d'une décision de `.bframe/DECISIONS.md` : signale-la à l'humain.
- Changement visuel : demande d'abord à l'humain. Références : `.bframe/DESIGN.md`, `ui/src/shell.css`.
- Après une avancée notable, mets à jour `.bframe/ETAT.md`.

## Portes d'entrée

- Crates Rust : `crates/README.md`
- Interface : `ui/README.md`
- Faux jeux de test : `fixtures/README.md`

## Stack

- Core Rust, seul propriétaire de l'état. L'UI, la CLI et le MCP sont des clients du Core.
- UI : React, TypeScript, Vite, coque Tauri.
- Racine des données : choisie par l'humain au premier lancement, retenue dans `%LOCALAPPDATA%\ModLab\settings.json`. `MODLAB_DATA_ROOT` passe d'abord en dev. La CLI exige `--data-root`. Rien en dur. Jamais de données dans le dépôt.
- Risque Mutagen : lis `.bframe/ARCHITECTURE.md` §8 avant de toucher aux plugins ou aux enregistrements.

## Conventions

- Code et commentaires en anglais. Docs et écran en français.
- Toute mutation suit le cycle : plan, approbation, snapshot, application, vérification, commit (ou rollback).
- N'écris jamais dans les dossiers du jeu hors de ce cycle.
- Ne supprime jamais pour de bon. Un gestionnaire qui perd un fichier est inutilisable. Deux exceptions :
  - sur demande, un élément de la corbeille interne que Windows refuse, avec confirmation dédiée (2026-11-29) ;
  - les fichiers que ModLab fabrique pendant une opération (2026-11-30).
- Le Core ne connaît ni un jeu ni une plateforme de mods : il passe par `GameAdapter` et `Provider`.

## Tests

- Teste le moteur contre les fixtures. Jamais contre le vrai jeu.
- Les tests de sécurité des fichiers sont non négociables.

## Avant de committer

- `cargo fmt -- --check`, `cargo clippy`, `cargo check`, `cargo test`.
- `npm --prefix ui run build`.
- Ne committe jamais si `cargo check` ou `npm run build` échoue.
- Conventional Commits : `<type>(scope): description`.

## Interdits

- Ne pousse jamais sans demande explicite.
- N'installe rien globalement.
- Ne touche à rien hors du dépôt et du dossier de données sans demander.
- Ne contourne jamais Nexus : les comptes sont bannis.
- L'IA passe toujours par `IA → MCP → niveaux de permission → Core`. Jamais d'accès direct au disque ou au shell.

## Équipe

L'orchestrateur bFrame délègue à `worker-sonnet`, `worker-haiku`, `worker-web`. Tâches : `.bframe/TACHES.md`.

## Skill caveman

Le skill `caveman` (`.claude/skills/caveman/`) existe dans le projet. Active-le avec `/caveman`. Il n'est pas actif par défaut.
