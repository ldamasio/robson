        INSERT INTO monthly_state (
            year, month, capital_base, carried_risk, realized_loss, trades_opened,
            month_peak_net, monthly_budget_model, boundary_reset_at, created_at
        )
        VALUES (
            $1, $2, $3, $4, 0, 0, 0,
            COALESCE(
    (SELECT monthly_budget_model
     FROM monthly_state
     WHERE (year, month) < ($1::SMALLINT, $2::SMALLINT)
     ORDER BY year DESC, month DESC
     LIMIT 1),
    'hwm_v1'
),
            $5, $5
        )
        ON CONFLICT (year, month) DO UPDATE SET
            capital_base = EXCLUDED.capital_base,
            carried_risk = EXCLUDED.carried_risk,
            realized_loss = 0,
            trades_opened = 0,
            month_peak_net = 0,
            boundary_reset_at = EXCLUDED.boundary_reset_at
