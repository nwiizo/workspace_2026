-- Run in the isolated pool_lab database. The last two columns have the same type.
CREATE TABLE lab_column_target (
    tenant_id INT NOT NULL,
    counter_id INT NOT NULL,
    amount INT NOT NULL DEFAULT 0,
    PRIMARY KEY (tenant_id, counter_id)
) ENGINE=InnoDB;
INSERT INTO lab_column_target (tenant_id, counter_id) VALUES (7,1), (7,2);

CREATE TABLE lab_column_receipt (
    tenant_id INT NOT NULL,
    request_id INT NOT NULL,
    counter_id INT NOT NULL,
    PRIMARY KEY (tenant_id, request_id),
    FOREIGN KEY (tenant_id, counter_id)
        REFERENCES lab_column_target (tenant_id, counter_id)
) ENGINE=InnoDB;

START TRANSACTION;
INSERT INTO lab_column_receipt VALUES (7,1,2);
UPDATE lab_column_target t
JOIN lab_column_receipt r USING (tenant_id, counter_id)
SET t.amount=t.amount+1;
SELECT 'before' AS phase, r.tenant_id, r.request_id, r.counter_id,
       a.amount AS counter_1, b.amount AS counter_2
FROM lab_column_receipt r
JOIN lab_column_target a ON a.tenant_id=r.tenant_id AND a.counter_id=1
JOIN lab_column_target b ON b.tenant_id=r.tenant_id AND b.counter_id=2;
ROLLBACK;

ALTER TABLE lab_column_receipt MODIFY counter_id INT NOT NULL AFTER tenant_id;

START TRANSACTION;
INSERT INTO lab_column_receipt VALUES (7,1,2);
UPDATE lab_column_target t
JOIN lab_column_receipt r USING (tenant_id, counter_id)
SET t.amount=t.amount+1;
SELECT 'positional' AS phase, r.tenant_id, r.request_id, r.counter_id,
       a.amount AS counter_1, b.amount AS counter_2
FROM lab_column_receipt r
JOIN lab_column_target a ON a.tenant_id=r.tenant_id AND a.counter_id=1
JOIN lab_column_target b ON b.tenant_id=r.tenant_id AND b.counter_id=2;
ROLLBACK;

START TRANSACTION;
INSERT INTO lab_column_receipt (tenant_id, request_id, counter_id) VALUES (7,1,2);
UPDATE lab_column_target t
JOIN lab_column_receipt r USING (tenant_id, counter_id)
SET t.amount=t.amount+1;
SELECT 'named' AS phase, r.tenant_id, r.request_id, r.counter_id,
       a.amount AS counter_1, b.amount AS counter_2
FROM lab_column_receipt r
JOIN lab_column_target a ON a.tenant_id=r.tenant_id AND a.counter_id=1
JOIN lab_column_target b ON b.tenant_id=r.tenant_id AND b.counter_id=2;
ROLLBACK;

DROP TABLE lab_column_receipt;
DROP TABLE lab_column_target;
