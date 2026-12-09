Bouton d'action Netmetrix, en cinq variantes et trois tailles.

**Le consommateur fournit** : le libellé (`children`), éventuellement `iconLeft` / `iconRight` (un nœud React), `onClick` et tout attribut natif de `<button>`.

- `primary` : l'action principale d'un écran, une seule par zone. Fond `accent`, lueur `shadow-accent`.
- `secondary` : action forte non prioritaire, fond `nmx-ink-600` (charbon).
- `outline` : actions de navigation ou alternatives, bordure `border-strong`.
- `ghost` : annuler, actions tertiaires.
- `danger` : suppression ou action destructrice, fond `status-crit`.
- Tailles : `sm` 34px (radius-sm), `md` 42px (radius-md, par défaut), `lg` 52px pour les héros.

À faire : libellés courts à l'infinitif (« Contacter », « Voir les services »). À éviter : deux boutons `primary` côte à côte ; un libellé blanc `primary` de moins de 14px en gras, car le blanc sur `accent` n'atteint que 2,2:1.
