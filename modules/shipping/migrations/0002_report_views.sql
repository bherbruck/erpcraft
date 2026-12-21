-- Shipping views of the reporting contract, version 1: one row per
-- shipment, with when it was promised and when it arrived, for on-time
-- performance by vendor or customer; and one row per load with its
-- tender. Their columns are declared in src/report_views.rs and must not
-- change within the version; see the kernel's src/report_view.rs.
-- erpcraft:requires kernel 34

CREATE VIEW report_v1.shipment WITH (security_barrier) AS
SELECT d.company_id,
       c.code AS company_code,
       d.id AS document_id,
       d.number AS document_number,
       d.status,
       d.doc_date,
       s.direction,
       s.party_id,
       s.carrier_account_id,
       ca.code AS carrier_code,
       s.service,
       s.tracking_number,
       s.warehouse_id,
       s.promised_date,
       s.expected_date,
       s.shipped_at,
       s.delivered_at,
       s.received_at,
       (s.delivered_at::date - COALESCE(s.promised_date, s.expected_date)) AS days_late,
       (SELECT count(*) FROM shipping_package p WHERE p.document_id = s.document_id)
           AS packages,
       (SELECT sum(p.weight) FROM shipping_package p WHERE p.document_id = s.document_id)
           AS weight,
       s.freight_amount,
       s.freight_currency,
       s.freight_to,
       s.load_id,
       (SELECT count(*) FROM shipping_exception e WHERE e.shipment_id = s.document_id)
           AS exceptions,
       d.custom
FROM shipping_shipment s
JOIN document d ON d.id = s.document_id
JOIN company c ON c.id = d.company_id
LEFT JOIN shipping_carrier_account ca ON ca.id = s.carrier_account_id
WHERE d.company_id IN (SELECT company_id FROM report_visible_company);

CREATE VIEW report_v1.load WITH (security_barrier) AS
SELECT d.company_id,
       c.code AS company_code,
       d.id AS document_id,
       d.number AS document_number,
       d.status,
       d.doc_date,
       l.planned_date,
       l.carrier_account_id,
       ca.code AS carrier_code,
       vt.code AS vehicle_type_code,
       l.rate,
       l.currency,
       l.dispatched_at,
       l.completed_at,
       (SELECT count(*) FROM shipping_load_stop st WHERE st.document_id = l.document_id)
           AS stops,
       (SELECT count(*) FROM shipping_load_shipment ls WHERE ls.document_id = l.document_id)
           AS shipments,
       (SELECT count(*) FROM shipping_tender t WHERE t.load_id = l.document_id) AS tenders,
       (SELECT min(t.sent_at) FROM shipping_tender t WHERE t.load_id = l.document_id)
           AS first_tendered_at,
       (SELECT max(t.responded_at) FROM shipping_tender t
        WHERE t.load_id = l.document_id AND t.status = 'accepted') AS accepted_at,
       d.custom
FROM shipping_load l
JOIN document d ON d.id = l.document_id
JOIN company c ON c.id = d.company_id
LEFT JOIN shipping_carrier_account ca ON ca.id = l.carrier_account_id
LEFT JOIN shipping_vehicle_type vt ON vt.id = l.vehicle_type_id
WHERE d.company_id IN (SELECT company_id FROM report_visible_company);

SELECT report_grant_select();
