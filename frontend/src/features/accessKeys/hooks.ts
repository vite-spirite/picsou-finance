import { useQuery, useQueryClient } from '@tanstack/react-query'
import { useInvalidatingMutation } from '@/hooks/use-invalidating-mutation'
import { getErrorStatus } from '@/lib/errors'
import { accessKeysApi, type CreateAccessKeyInput } from './api'

/** Lists the current member's own access-keys (the endpoint is scoped to the caller). */
export function useAccessKeys() {
  return useQuery({
    queryKey: ['accessKeys'],
    queryFn: () => accessKeysApi.list(),
  })
}

export function useCreateAccessKey() {
  return useInvalidatingMutation({
    mutationFn: (data: CreateAccessKeyInput) => accessKeysApi.create(data),
    invalidates: [['accessKeys']],
    awaitRefresh: true,
  })
}

export function useRevokeAccessKey() {
  const queryClient = useQueryClient()
  return useInvalidatingMutation({
    mutationFn: (id: number) => accessKeysApi.revoke(id),
    // 404: deleted in another tab. The list is read again, or its row would stay on screen and
    // refuse every new try. After a 404 only, and without waiting for it: a read from a server that
    // is down replaces the page with /error/500, and one that hangs would hold the error back.
    onError: (error) => {
      if (getErrorStatus(error) === 404) void queryClient.invalidateQueries({ queryKey: ['accessKeys'] })
    },
    invalidates: [['accessKeys']],
    awaitRefresh: true,
  })
}

export function useDeleteRevokedAccessKey() {
  return useInvalidatingMutation({
    // 404: already gone, deleted in another tab or by a call whose answer was lost. The member has
    // what they asked for, so it is a success, not an error to show.
    mutationFn: (id: number) =>
      accessKeysApi.deleteRevoked(id).catch((error: unknown) => {
        if (getErrorStatus(error) !== 404) throw error
      }),
    invalidates: [['accessKeys']],
    awaitRefresh: true,
  })
}
