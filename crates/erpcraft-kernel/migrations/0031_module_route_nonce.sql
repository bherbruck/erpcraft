-- Signed module routes: replays refused, and one secret per route.
--
-- A timestamped signature is taken once per binding: the digest of each
-- signature a binding took is kept until twice the route's tolerance has
-- passed (the job `module_route.nonces` forgets older ones), and a second
-- request with it is refused.
CREATE TABLE module_route_nonce (
    binding_id uuid NOT NULL REFERENCES module_route_binding (id) ON DELETE CASCADE,
    -- The SHA-256 of the signature, in hex.
    digest text NOT NULL,
    seen_at timestamptz NOT NULL DEFAULT now(),
    PRIMARY KEY (binding_id, digest)
);
CREATE INDEX module_route_nonce_seen ON module_route_nonce (seen_at);

-- Two active bindings of a route with one secret would both verify a
-- request, and it would run as whichever was made first. Of any such
-- bindings already made, the first stays active and the others are made
-- inactive; from now on a secret is used by one active binding of a route.
-- The index holds a digest of the secret, which may be long.
UPDATE module_route_binding b SET active = false
WHERE b.active AND EXISTS (
    SELECT 1 FROM module_route_binding o
    WHERE o.active AND o.module = b.module AND o.route = b.route AND o.secret = b.secret
      AND (o.created_at, o.id) < (b.created_at, b.id)
);
CREATE UNIQUE INDEX module_route_binding_secret
    ON module_route_binding (module, route, md5(secret)) WHERE active;
