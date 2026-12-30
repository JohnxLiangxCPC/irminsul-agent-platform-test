INSERT INTO irminsul.project_roles (tenant_id, project_id, actor_id, role) VALUES
    ('north', 'review', 'alice', 'author'),
    ('north', 'review', 'bob', 'viewer'),
    ('north', 'review', 'pat', 'publisher'),
    ('north', 'other', 'alice', 'author'),
    ('south', 'review', 'alice', 'viewer');

INSERT INTO irminsul.connections (tenant_id, project_id, id, slug, secret_ref) VALUES
    ('north', 'review', '00000000-0000-0000-0000-000000000001', 'sandbox', 'secret://north/review'),
    ('north', 'review', '00000000-0000-0000-0000-000000000002', 'restricted', 'secret://north/limited'),
    ('south', 'review', '00000000-0000-0000-0000-000000000003', 'sandbox', 'secret://south/review'),
    ('north', 'other', '00000000-0000-0000-0000-000000000004', 'sandbox', 'secret://north/other');

INSERT INTO irminsul.connection_grants (tenant_id, project_id, actor_id, connection_id) VALUES
    ('north', 'review', 'alice', '00000000-0000-0000-0000-000000000001'),
    ('north', 'review', 'bob',   '00000000-0000-0000-0000-000000000002'),
    ('south', 'review', 'alice', '00000000-0000-0000-0000-000000000003'),
    ('north', 'other', 'alice',  '00000000-0000-0000-0000-000000000004');

INSERT INTO irminsul.agents (tenant_id, project_id, id, slug) VALUES
    ('north', 'review', '00000000-0000-0000-0000-000000000011', 'same'),
    ('south', 'review', '00000000-0000-0000-0000-000000000012', 'same'),
    ('north', 'other', '00000000-0000-0000-0000-000000000013', 'same');
