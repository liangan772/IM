-- 0002_cert_seq.sql
-- 证书编号里的 Base32 段需要一个单调序号。
--
-- 为什么不复用 certificates.id（uuid v7 的低位）：v7 的低位是随机数，
-- 用它做编号等于让编号随机跳，运营对号入座时没法判断「今天的证书是不是
-- 连着发的」。独立序列还有一个好处：作废的编号不会被回收，重复编号在
-- 唯一索引上直接报错而不是悄悄覆盖。

BEGIN;

CREATE SEQUENCE IF NOT EXISTS certificate_code_seq
    AS bigint
    START WITH 1
    INCREMENT BY 1
    NO MAXVALUE
    CACHE 8;

COMMENT ON SEQUENCE certificate_code_seq IS '证书编号 Base32 段的单调序号';

COMMIT;
