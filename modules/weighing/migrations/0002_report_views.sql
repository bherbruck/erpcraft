-- Weighing views of the reporting contract, version 1: one row per scale
-- ticket and one per attribute measured on it. Their columns are declared
-- in src/report_views.rs and must not change within the version; see the
-- kernel's src/report_view.rs.
-- erpcraft:requires kernel 34

CREATE VIEW report_v1.scale_ticket WITH (security_barrier) AS
SELECT d.company_id,
       c.code AS company_code,
       d.id AS document_id,
       d.number AS document_number,
       d.status,
       d.doc_date,
       t.direction,
       t.scale_id,
       s.code AS scale_code,
       t.vehicle_id,
       v.code AS vehicle_code,
       t.party_entity,
       t.party_id,
       t.item_id,
       t.warehouse_id,
       t.weight_uom,
       t.gross,
       t.gross_at,
       t.tare,
       t.tare_at,
       t.tare_source,
       t.net,
       t.reference,
       t.source_system,
       t.external_id,
       t.corrects_id,
       t.void_reason,
       (SELECT count(*) FROM document_link l
        WHERE l.from_id = t.document_id AND l.kind = 'scale_ticket') AS documents,
       d.custom
FROM weighing_ticket t
JOIN document d ON d.id = t.document_id
JOIN company c ON c.id = d.company_id
JOIN weighing_scale s ON s.id = t.scale_id
LEFT JOIN weighing_vehicle v ON v.id = t.vehicle_id
WHERE d.company_id IN (SELECT company_id FROM report_visible_company);

CREATE VIEW report_v1.scale_ticket_reading WITH (security_barrier) AS
SELECT d.company_id,
       c.code AS company_code,
       d.id AS document_id,
       d.number AS document_number,
       d.status,
       d.doc_date,
       r.attribute,
       r.value,
       r.text_value,
       r.uom
FROM weighing_reading r
JOIN document d ON d.id = r.document_id
JOIN company c ON c.id = d.company_id
WHERE d.company_id IN (SELECT company_id FROM report_visible_company);
