document.querySelectorAll('[data-quiz]').forEach(group=>{
  const button=group.querySelector('button');
  const feedback=group.querySelector('[role="status"]');
  button.addEventListener('click',()=>{
    const answer=group.querySelector('input:checked');
    if(!answer){feedback.textContent='Choose an answer first, then check your reasoning.';return;}
    feedback.textContent=answer.value===group.dataset.answer
      ? 'Correct. '+group.dataset.explanation
      : 'Try again. '+group.dataset.hint;
  });
});
const trace=document.querySelector('[data-trace]');
if(trace){
  const stages=[
    ['1 · Observe','A chargeback is delivered as a HardSignal event. GraphRegistry routes the message to the transaction actor.'],
    ['2 · Remember','The receiving actor records the signal in its own state. Current state and audit history live in memory; process restart loses them.'],
    ['3 · Reason','The actor constructs local context and applies its gate. If scoring is needed, it awaits the scorer and records the outcome. CPU-bound model execution belongs in the shared worker pool.'],
    ['4 · Communicate','A sufficiently large confidence change produces bounded neighbor events. Each recipient updates its own state; nobody reaches into a peer.'],
    ['5 · Act — extension','Current SCG can display a decision or answer. A future external action needs a separate executor, a permitted command, and a durable receipt. This step is a proposal.'],
    ['6 · Verify and update — extension','Compare the observed result with the intended result. Store verified evidence, revise a claim or strategy, then evaluate on later tasks. This feedback loop is not implemented.']
  ];
  let position=0;
  const title=trace.querySelector('h3'),body=trace.querySelector('[role="status"]');
  const render=()=>{title.textContent=stages[position][0];body.textContent=stages[position][1];};
  trace.querySelector('button').addEventListener('click',()=>{position=(position+1)%stages.length;render();});
  render();
}

const answerForm=document.querySelector('[data-answer-form]');
if(answerForm){
  const field=answerForm.querySelector('textarea');
  const status=answerForm.querySelector('[data-save-status]');
  const lesson=answerForm.dataset.lesson;
  const key='scg-course:'+lesson;
  const quizzes=[...document.querySelectorAll('[data-quiz]')];
  try{
    const draft=JSON.parse(localStorage.getItem(key)||'null');
    if(draft){
      field.value=typeof draft.text==='string'?draft.text:'';
      quizzes.forEach((quiz,i)=>{
        const selected=[...quiz.querySelectorAll('input')].find(input=>input.value===draft.choices?.[i]);
        if(selected) selected.checked=true;
      });
      status.textContent='Browser draft restored. Save an answer file to make it available to your teacher.';
    }
  }catch{status.textContent='Browser draft storage is unavailable. Save an answer file before closing.';}
  const storeDraft=()=>{
    try{
      localStorage.setItem(key,JSON.stringify({text:field.value,choices:quizzes.map(quiz=>quiz.querySelector('input:checked')?.value||null)}));
      status.textContent='Draft saved in this browser. Your teacher can review it only after you save the answer file.';
    }catch{status.textContent='Could not save the browser draft. Use Save answer file before closing.';}
  };
  field.addEventListener('input',storeDraft);
  quizzes.forEach(quiz=>quiz.addEventListener('change',storeDraft));
  const download=(text,filename)=>{
    const url=URL.createObjectURL(new Blob([text],{type:'text/markdown;charset=utf-8'}));
    const link=document.createElement('a');
    link.href=url;link.download=filename;document.body.appendChild(link);link.click();link.remove();
    setTimeout(()=>URL.revokeObjectURL(url),1000);
    status.textContent='Download requested. Place '+filename+' in SCG/answers/ for your teacher to review next session.';
  };
  answerForm.querySelector('[data-save-answer]').addEventListener('click',async()=>{
    if(!field.value.trim()){status.textContent='Write your explanation before saving.';field.focus();return;}
    const savedAt=new Date().toISOString();
    const filename=lesson+'-'+savedAt.replace(/[:.]/g,'-')+'.md';
    const selections=quizzes.map((quiz,i)=>{
      const selected=quiz.querySelector('input:checked');
      return '### Question '+(i+1)+'\n'+quiz.querySelector('legend').textContent.trim()+'\n\nSelected: '+(selected?selected.closest('label').textContent.trim():'Not answered');
    }).join('\n\n');
    const text='# Answers: '+lesson+'\n\nSaved: '+savedAt+'\nStatus: awaiting teacher review; no mastery inferred.\n\n## Quiz selections\n\n'+selections+'\n\n## Written explanation\n\n'+field.value.trim()+'\n';
    if(typeof window.showSaveFilePicker==='function'){
      try{
        const handle=await window.showSaveFilePicker({suggestedName:filename,types:[{description:'Lesson answers (Markdown)',accept:{'text/markdown':['.md']}}]});
        const writable=await handle.createWritable();await writable.write(text);await writable.close();
        status.textContent='Answer file saved. If you chose SCG/answers/, your teacher can read it next session. No notification was sent.';
        return;
      }catch(error){
        if(error.name==='AbortError'){status.textContent='Save canceled. Your browser draft remains available if storage is enabled.';return;}
        status.textContent='Direct save was unavailable; requesting a download instead.';
      }
    }
    download(text,filename);
  });
}
