import type {RuntimeProfileCatalogEntry} from './runtimeSurface';

/** Alias only the old bundled identity; stored and user-chosen names stay intact. */
export function bundledProfileDisplayName(
  profileId: string,
  storedName: string,
  basePackId: unknown,
): string {
  return profileId === 'defaults' && storedName === 'Tobkiri Defaults'
    && (basePackId === 'defaultspack' || basePackId === 'defaults-basepack')
    ? 'Tobkiri Harness'
    : storedName;
}

/** Read the Base identity from the captured catalog without changing its bytes. */
export function catalogProfileDisplayName(entry: RuntimeProfileCatalogEntry): string {
  return bundledProfileDisplayName(
    entry.profile_id,
    entry.display_name,
    entry.bindings?.base?.pack_id,
  );
}
