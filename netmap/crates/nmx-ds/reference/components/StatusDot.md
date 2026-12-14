Pastille de statut en direct, avec pulsation et libellé facultatifs.

**Le consommateur fournit** : `status` (`ok`, `warn`, `crit`, `info`, `idle`), `label`, `pulse` et `size` (px, 9 par défaut).

- Toujours un `label` : la couleur seule ne suffit pas à distinguer ok et crit.
- `pulse` uniquement pour un état en cours de surveillance active, une seule pastille pulsante par vue.
