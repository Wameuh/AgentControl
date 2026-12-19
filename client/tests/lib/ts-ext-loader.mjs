// Hook de résolution Node : les modules src/ importent entre eux SANS
// extension (« ../core/dom ») — convention bundler/Vite. Node
// n'accepte que « .ts » explicite pour le type stripping. Ce hook
// réessaie avec « .ts » puis « /index.ts » (modules dossier, ex.
// i18n) quand la specifier relative ne résout pas.
// Usage : register() depuis le fichier de test AVANT l'import dynamique.
export async function resolve(specifier, context, next) {
  if ((specifier.startsWith("./") || specifier.startsWith("../")) &&
      !/\.(ts|js|mjs|json)$/.test(specifier)) {
    try {
      return await next(`${specifier}.ts`, context);
    } catch {
      return next(`${specifier}/index.ts`, context);
    }
  }
  return next(specifier, context);
}
