mod common;

use anyhow::Result;
use common::Fixture;
use sqlx::PgPool;

async fn rejects(pool: &PgPool, statement: &'static str, code: &str) {
    let error = sqlx::query(statement).execute(pool).await.err();
    assert_eq!(
        error
            .as_ref()
            .and_then(sqlx::Error::as_database_error)
            .and_then(|e| e.code())
            .as_deref(),
        Some(code),
        "{error:?}"
    );
}

#[sqlx::test(migrations = "../../migrations")]
async fn limits_and_run_output_guards(pool: PgPool) -> Result<()> {
    let f = Fixture::new(pool.clone()).await?;
    let item = f.item("gear").await?;
    let bom = f.bom("route", item).await?;
    f.make(item, bom, 2).await?;
    for statement in [
        "UPDATE system_setting SET capacity_limit_pct = 0.99",
        "UPDATE system_setting SET capacity_buffer_days = -1",
        "UPDATE work_center SET capacity_limit_pct = 100.01",
    ] {
        rejects(&pool, statement, "23514").await;
    }
    sqlx::raw_sql(
        "INSERT INTO mrp_run (id, admission_seq, base_firming_seq, status, engine_version, snapshot_at, calc_horizon_date)
         VALUES (uuidv7(),1,0,'running','test',now(),current_date);
         INSERT INTO mrp_planned_order (id,mrp_run_id,item_id,site_location_id,demand_pool_id,item_source_id,
                order_type,bom_id,bom_revision_id,quantity, start_qty,required_release_date,release_date,receipt_date,available_date,trigger_type)
         SELECT uuidv7(),r.id,s.item_id,s.site_location_id,default_demand_pool_id(),s.id,
                'work',s.bom_id,s.bom_revision_id,1, 1,current_date,current_date,current_date,current_date,'mrp_shortage'
         FROM item_source s CROSS JOIN mrp_run r;
         INSERT INTO mrp_run_operation SELECT r.id,o.bom_revision_id,o.id,1,98,100 FROM mrp_run r CROSS JOIN bom_operation o;
         INSERT INTO mrp_run_component SELECT mrp_run_id,bom_revision_id,uuidv7(),bom_operation_id,1,1,1,98,false FROM mrp_run_operation;
         INSERT INTO mrp_planned_order_load SELECT p.mrp_run_id,p.id,o.id,o.work_center_id,current_date,10
         FROM mrp_planned_order p CROSS JOIN bom_operation o;
         INSERT INTO mrp_capacity_load SELECT r.id,w.id,current_date,10,20,20 FROM mrp_run r CROSS JOIN work_center w;
         INSERT INTO mrp_action_message (id,mrp_run_id,item_id,site_location_id,demand_pool_id,action_type,reason)
         SELECT uuidv7(),mrp_run_id,item_id,site_location_id,demand_pool_id,'capacity_delay','Test' FROM mrp_planned_order;"
    ).execute(&pool).await?;
    for statement in [
        "UPDATE mrp_run_operation SET operation_yield_pct=0",
        "UPDATE mrp_run_component SET component_yield_pct=101",
        "UPDATE mrp_capacity_load SET load_s=21",
        "UPDATE mrp_capacity_load SET load_s=19",
        "UPDATE mrp_capacity_load SET existing_s=0,load_s=0",
        "UPDATE mrp_capacity_load SET capacity_s=-1",
        "UPDATE mrp_planned_order_load SET load_s=0",
    ] {
        rejects(&pool, statement, "23514").await;
    }
    sqlx::query("UPDATE mrp_run SET status='published'")
        .execute(&pool)
        .await?;
    for statement in [
        "DELETE FROM mrp_run_operation",
        "UPDATE mrp_run_component SET component_yield_pct=100",
        "INSERT INTO mrp_run_operation SELECT mrp_run_id,bom_revision_id,uuidv7(),2,100,98 FROM mrp_run_operation",
        "INSERT INTO mrp_run_component SELECT mrp_run_id,bom_revision_id,uuidv7(),bom_operation_id,1,1,1,100,false FROM mrp_run_operation",
        "DELETE FROM mrp_capacity_load",
        "UPDATE mrp_planned_order_load SET load_s=9",
        "INSERT INTO mrp_capacity_load SELECT mrp_run_id,work_center_id,current_date+1,10,0,5 FROM mrp_capacity_load",
        "INSERT INTO mrp_planned_order_load SELECT mrp_run_id,planned_order_id,bom_operation_id,work_center_id,current_date+1,1 FROM mrp_planned_order_load",
    ] {
        rejects(&pool, statement, "MR001").await;
    }
    Ok(())
}
