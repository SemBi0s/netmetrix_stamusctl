Tuile KPI : grande valeur en mono, libellé, delta coloré selon la tendance.

**Le consommateur fournit** : `label`, `value`, éventuellement `unit`, `delta` (texte), `trend` (`up`, `down`, `flat`), `goodWhen` (`up` ou `down`) et `icon`.

- La couleur du delta dépend de `goodWhen` : une latence qui baisse (`trend="down" goodWhen="down"`) est `status-ok`.
- Valeurs en `font-mono` 34px ; garder les décimales cohérentes dans une même rangée.
- Placer plusieurs tuiles dans une `Card` ou une grille, pas de bordure propre.
