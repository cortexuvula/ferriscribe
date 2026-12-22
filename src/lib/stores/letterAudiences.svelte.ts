import type { LetterAudience } from '../types/letterAudience';
import {
  listLetterAudiences,
  upsertLetterAudience as apiUpsert,
  deleteLetterAudience as apiDelete,
} from '../api/letterAudiences';
import { formatError } from '../types/errors';
import { sanitizedErr } from '../utils/sanitizedErr';

function createLetterAudiencesStore() {
  let audiences = $state<LetterAudience[]>([]);
  let loading = $state(false);
  let error = $state<string | null>(null);

  async function list() {
    loading = true;
    error = null;
    try {
      audiences = await listLetterAudiences();
    } catch (e) {
      error = formatError(e) || 'Failed to load audiences';
      console.error('Failed to load letter audiences:', sanitizedErr(e));
    } finally {
      loading = false;
    }
  }

  async function upsert(audience: LetterAudience) {
    error = null;
    try {
      const updated = await apiUpsert(audience);
      const index = audiences.findIndex((a) => a.id === updated.id);
      // Reassign (not in-place mutate) for consistency with sibling stores
      // (recordings, pipeline, chat) that all reassign a new array. Svelte 5
      // tracks deep mutations, but the inconsistency is a maintenance trap.
      if (index >= 0) {
        audiences = [...audiences.slice(0, index), updated, ...audiences.slice(index + 1)];
      } else {
        audiences = [...audiences, updated];
      }
      return updated;
    } catch (e) {
      const msg = formatError(e) || 'Failed to save audience';
      error = msg;
      throw e;
    }
  }

  async function remove(id: string) {
    error = null;
    try {
      await apiDelete(id);
      audiences = audiences.filter((a) => a.id !== id);
    } catch (e) {
      const msg = formatError(e) || 'Failed to delete audience';
      error = msg;
      throw e;
    }
  }

  return {
    get audiences() {
      return audiences;
    },
    get loading() {
      return loading;
    },
    get error() {
      return error;
    },
    list,
    upsert,
    delete: remove,
  };
}

export const letterAudiences = createLetterAudiencesStore();
