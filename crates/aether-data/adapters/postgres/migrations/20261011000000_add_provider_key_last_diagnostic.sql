-- Latest observed per-key scheduling or execution diagnostic (nullable JSONB).
ALTER TABLE public.provider_api_keys
    ADD COLUMN IF NOT EXISTS last_diagnostic jsonb;

-- Partial index for listing keys with diagnostics ordered by observed_at_ms DESC, id ASC.
CREATE INDEX IF NOT EXISTS idx_provider_api_keys_last_diagnostic_observed_at_desc
    ON public.provider_api_keys (
        ((last_diagnostic ->> 'observed_at_ms')::bigint) DESC,
        id ASC
    )
    WHERE last_diagnostic IS NOT NULL;
