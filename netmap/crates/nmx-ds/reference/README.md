Netmetrix accompagne les équipes IT en performance, observabilité, réseaux et cybersécurité. La marque est technique, précise et rassurante : un charbon profond, un vert signature qui signale ce qui fonctionne, des chiffres mis en avant.

> Mesurer, Tester, **Analyser** & **Sécuriser**

La promesse de marque se compose toujours en `display` (Aptos Display), avec « Analyser » et « Sécuriser » en `accent-hover`.

## Contenu et ton

- Écrire en français, au « nous » pour Netmetrix et au « vous » pour le client : « Nous accompagnons les équipes IT dans leur transformation digitale. »
- Phrases courtes et factuelles. Le vocabulaire du métier est assumé : observabilité, latence p95, disponibilité, incidents.
- Les chiffres parlent : « 99.98 % », « ↓ 12ms », « 1.4k req/s ». Toujours en `font-mono`.
- Titres en casse de phrase (« Performance IT & sécurité ») ; les capitales sont réservées aux eyebrows (`eyebrow`) et au logotype.
- Boutons à l'infinitif : « Contacter », « Voir les services », « Annuler ».
- Pas d'emoji. Les flèches ▲ ▼ ↑ ↓ ↗ servent de signes, pas de décoration.

## Couleur

- Le thème **sombre est natif** à la marque (charbon) ; le thème clair est le défaut des interfaces. Les deux partagent les mêmes alias sémantiques : n'utiliser les primitives `nmx-*` que pour les cas que les alias ne couvrent pas.
- Fonds : `surface-page` pour la page, `surface-card` pour les cartes et champs, `surface-sunken` pour les zones enfoncées, `surface-inverse` pour un bandeau inversé.
- Texte : `text-strong` (titres, valeurs), `text-body` (courant), `text-muted` (libellés). `text-faint` uniquement pour les placeholders : il est sous 4,5:1.
- Accent : `accent` (vert signature `nmx-green` #84bd46) pour l'action principale et l'état actif ; `accent-hover` (olive) pour les liens et les eyebrows ; `accent-soft` pour les fonds teintés.
- Texte sur l'accent : en clair, `text-on-accent` est blanc et n'atteint que 2,2:1 (valeur de la marque, conservée). Pour du texte courant sur fond vert, utiliser `accent-contrast`.
- Statuts de supervision : `status-ok`, `status-warn`, `status-crit`, `status-info`. Toujours accompagnés d'un mot (Badge, StatusDot avec `label`) : le vert et le rouge ne se distinguent pas par la seule teinte.
- Le vert est rare et signifiant : jamais de grands aplats verts dans l'interface, hors bouton primaire et visuels de marque.

## Typographie

- `display` (Aptos Display) : titres et chiffres de héros — `display-xl` 76px à `h4` 20px, interlettrage négatif (`ls-tight`, `ls-snug`).
- `body` (Aptos) : texte et interface — `body-lg` 18px, `body` 16px (défaut), `body-sm` 14px, `caption` 13px, `micro` 11px.
- `mono` (JetBrains Mono) : métriques, deltas, codes — `metric` 34px pour les KPI.
- `eyebrow` : Aptos gras 13px, capitales, `ls-eyebrow` 0.16em, couleur `accent-hover` (classe `.nmx-eyebrow` de `bundle.css`).
- Aptos et Aptos Display sont les polices de Microsoft 365 : elles s'affichent là où elles sont installées (Windows, Office) ; ailleurs, la pile retombe sur Segoe UI puis la police système. Aucun fichier de police n'est embarqué pour elles. JetBrains Mono reste la police des chiffres.

## Espacement, rayons, relief

- Grille de 4px : `space-1` 4px à `space-32` 128px. Padding de carte `space-6`, gouttière `gutter` 24px, contenu `container-max` 1200px (tableaux de bord : `container-wide` 1320px).
- Rayons : `radius-sm` boutons sm, `radius-md` boutons et champs, `radius-lg` cartes, `radius-pill` badges, compteurs et interrupteurs.
- Ombres froides teintées charbon et retenues : `shadow-sm` par défaut, `shadow-lg` au survol, `shadow-accent` seulement sous le bouton primaire. Pas de dégradés décoratifs.
- Bordures `border-width` 1px en `border-default` ; `border-subtle` pour les séparateurs internes.

## États et mouvement

- Focus clavier : contour `accent` de 2px décalé de 2px (`:focus-visible`) ; les champs ajoutent un halo `focus-ring` de 3px.
- Survol : bouton `brightness(1.06)`, carte interactive soulevée de 2px avec `shadow-lg`. Pression : translation de 1px.
- Désactivé : opacité 0.5 et curseur `not-allowed`.
- Durées `dur-fast` 120ms (couleurs), `dur-base` 200ms (élévation, interrupteur), `dur-slow` 320ms ; courbes `ease-standard` et `ease-out`.

## Logo et iconographie

- Logo : `assets/Logos` — `netmetrix-logo.png` sur fond clair, `netmetrix-logo-white.png` sur charbon, `netmetrix-mark.png` (l'œil) pour les usages compacts. L'œil de la visibilité, avec ses barres vertes de mesure, est le symbole de la marque : ne pas le redessiner.
- Aucun jeu d'icônes n'est fourni : les composants acceptent n'importe quel nœud via `iconLeft` / `icon`. Utiliser des pictogrammes au trait simples, monochromes, en `text-muted` ; ne pas utiliser d'emoji.

## Composants

Huit composants React 18 dans `window.NetmetrixDesignSystem_955cc8` : `Button`, `Badge`, `Card`, `MetricStat`, `StatusDot`, `Input`, `Switch`, `Tabs`. Ils lisent les tokens par variables CSS : charger les tokens et `components/bundle.css` avant `components/bundle.js`. Pour un tableau de bord, composer `Card` + `MetricStat` + `StatusDot` + `Tabs`.


---

## Consuming this system (generated — do not edit)

Every path named below is under `project/` in this design system: read `project/api/tokens.md`, not `api/tokens.md`.

`components/bundle.js` defines `window.NetmetrixDesignSystem_955cc8` (8 components); `components/bundle.css` is its stylesheet; `tokens.css` is every token as a CSS variable plus `@font-face` for the fonts. `components/bundle.css` reads its variables from `tokens.css`. The bundle needs react 18 (not packed in this system: bring your own copy) (`window.React`), react-dom 18 (not packed in this system: bring your own copy) (`window.ReactDOM`), loaded before it. Build any UI by mounting these components; never hand-build a control or draw an icon the system provides.

- **Standalone page:** inline `tokens.css` and `components/bundle.css` in a `<style>`, then the library files and `components/bundle.js` as classic scripts (a file containing `</style`, `</script` or `<!--` breaks an inline element: write the sequence `<\/style`, `<\/script` or `\x3C!--` in your copy, or load that file by URL).
- **Design canvas:** bring `tokens.css`, `components/bundle.css`, `components/bundle.js` and `components/index.d.ts` (for the editor’s props panel) onto the canvas in full, as the canvas type’s design-system components reference says (a server-side copy first where it offers one); in each artboard that uses this system, right after the `support.js` line, load `tokens.css` first, then the stylesheet, then the script; skip the library files (the artboard supplies React); mount with `<x-import component-from-global-scope="NetmetrixDesignSystem_955cc8.<Comp>" …>`.
- **Slides deck, or any surface that cannot run the bundle:** tokens only — the values are on `api/tokens.md`; the deck takes `tokens.json` by file path for its colour pickers.

**Read, per thing:** a component’s props, parts and examples: `api/components/<Comp>.md`; token values: `api/tokens.md`; stored assets and their paths: `api/assets/<Group>.md`. After this README, fetch the cards and fonts you need in ONE message as parallel calls — none depends on another.

**Two rules.** Before you use a thing — a component, a token group, an icon, an asset — read its card from the index below; a value you did not read from a card is a guess. `tokens.json`, `manifest.json`, `components/index.d.ts` and `design-system.json` are sources for tools: hand them over. `components/<Comp>/README.md` and `assets/<Group>/README.md` are the long-form second read a card links to; `SKILL.md` and `artifact-type/` beside them are authoring guidance, not needed to consume the system.

## Index (generated — do not edit)

**Tokens**

- `api/tokens.md` — Every token: surface, text, fill, border, palette, type, spacing, radius, shadow, font-size, font-weight, line-height, letter-spacing, border-width, duration, easing, layout, z-index. (20.7k)

**Icons and assets**

- `api/assets/Logos.md` — 3 files, by asset id. (1.4k)

**Components** (`api/components/<Comp>.md`, 8)

- **Data display**: `Badge` — Libellé compact de statut ou de catégorie · `MetricStat` — Tuile KPI : grande valeur en mono, libellé, delta coloré selon la tendance · `StatusDot` — Pastille de statut en direct, avec pulsation et libellé facultatifs
- **Actions**: `Button` — Bouton d'action Netmetrix, en cinq variantes et trois tailles
- **Layout**: `Card` — Conteneur de surface : le panneau de base des tableaux de bord, des pages marketing et des formulaires
- **Forms**: `Input` — Champ texte avec libellé, icône de tête facultative et texte d'aide ou d'erreur · `Switch` — Interrupteur marche/arrêt, vert lorsqu'il est activé
- **Navigation**: `Tabs` — Barre d'onglets soulignée, avec compteurs facultatifs
