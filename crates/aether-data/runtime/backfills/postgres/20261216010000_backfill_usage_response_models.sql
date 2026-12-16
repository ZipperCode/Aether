-- The lifecycle runner decodes gzip and applies the same protocol-specific
-- model extraction as usage details, then updates only missing metadata.
DECLARE usage_response_models NO SCROLL CURSOR FOR
SELECT u.request_id,
       COALESCE(u.endpoint_api_format, u.api_format) AS provider_format,
       COALESCE(a.response_headers, u.response_headers) AS response_headers,
       CASE WHEN a.response_body_state IS NULL OR a.response_body_state IN ('inline', 'reference')
            THEN u.response_body END AS response_body,
       CASE WHEN a.response_body_state IS NULL OR a.response_body_state IN ('inline', 'reference')
            THEN COALESCE(b.payload_gzip, u.response_body_compressed) END AS payload_gzip
FROM public.usage u
LEFT JOIN public.usage_http_audits a ON a.request_id = u.request_id
LEFT JOIN public.usage_body_blobs b
       ON b.request_id = u.request_id AND b.body_field = 'response_body'
      AND b.body_ref = 'usage://request/' || u.request_id || '/response_body'
      AND (b.body_ref = btrim(a.response_body_ref)
           OR b.body_ref = btrim(u.request_metadata->>'response_body_ref'))
WHERE u.status NOT IN ('pending', 'streaming')
  AND (u.request_metadata IS NULL OR json_typeof(u.request_metadata) IN ('object', 'null'))
  AND NULLIF(btrim(u.request_metadata->>'provider_response_model'), '') IS NULL
  AND (u.response_body IS NOT NULL OR u.response_body_compressed IS NOT NULL
       OR b.body_ref IS NOT NULL OR a.response_headers IS NOT NULL OR u.response_headers IS NOT NULL);
