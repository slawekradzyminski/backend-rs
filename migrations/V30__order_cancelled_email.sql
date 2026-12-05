-- The ORDER_CANCELLED customer email (backend-rs 1.5.0). With email delivery the
-- backend records it in email_event, whose type constraint lists every template.
-- The constraint is replaced by name, as in V10.
DO $migration$
BEGIN
    IF to_regclass('email_event') IS NULL THEN
        RETURN;
    END IF;

    ALTER TABLE email_event DROP CONSTRAINT IF EXISTS ck_email_event_type;
    ALTER TABLE email_event
        ADD CONSTRAINT ck_email_event_type CHECK (type IN (
            'GENERIC', 'PASSWORD_RESET_REQUESTED', 'PASSWORD_RESET_CONFIRMED',
            'BACK_IN_STOCK', 'ORDER_SHIPPED', 'ORDER_DELIVERED', 'RETURN_UPDATED',
            'PAYMENT_RECEIVED', 'PAYMENT_FAILED', 'SHIPMENT_OUT_FOR_DELIVERY', 'SHIPMENT_DELIVERY_FAILED',
            'LOYALTY_POINTS_EARNED', 'GIFT_CARD_ISSUED', 'ORDER_CANCELLED'));
END
$migration$;
